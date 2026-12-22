//! Finds ONVIF cameras: asks the local network which video devices are there
//! (WS-Discovery) and reads the name and the brand they announce.
//!
//! Nothing here identifies the user or the computer, and no login is sent. What
//! a device answers is only shown to the user and used to choose which video
//! paths to try first. The addresses inside an answer are ignored: any device
//! could write another one there.

use std::collections::{BTreeMap, BTreeSet};
use std::hash::{BuildHasher, Hasher, RandomState};
use std::io;
use std::net::{Ipv4Addr, SocketAddr, SocketAddrV4};
use std::sync::Arc;
use std::time::Duration;

use tokio::net::UdpSocket;
use tokio::task::JoinSet;

use crate::brands::{self, Brand};

/// Multicast group and port of WS-Discovery.
const GROUP: SocketAddrV4 = SocketAddrV4::new(Ipv4Addr::new(239, 255, 255, 250), 3702);

/// How long to wait for answers after each time the question is sent: it goes
/// twice, because a lost packet is not sent again by the network.
const WAITS: [Duration; 2] = [Duration::from_millis(500), Duration::from_millis(2500)];

/// Pause after an error while waiting for answers.
const RETRY_PAUSE: Duration = Duration::from_millis(50);

/// Largest answer possible in a UDP packet.
const MAX_ANSWER: usize = 64 * 1024;

/// Longest device name shown, in characters.
const MAX_NAME: usize = 40;

/// Start of the ONVIF facts in an answer, like
/// `onvif://www.onvif.org/name/Garage%20camera`.
const SCOPE_PREFIX: &str = "onvif://www.onvif.org/";

/// What a camera says about itself.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Announcement {
    /// Name and model, ready to show.
    pub name: Option<String>,
    pub brand: Option<&'static Brand>,
}

/// Asks for ONVIF cameras on the networks of `interfaces`, the computer's own
/// addresses. Only answers that come from `hosts` count.
pub async fn discover(
    interfaces: BTreeSet<Ipv4Addr>,
    hosts: Arc<BTreeSet<Ipv4Addr>>,
) -> BTreeMap<Ipv4Addr, Announcement> {
    let mut questions = JoinSet::new();
    for interface in interfaces {
        let hosts = hosts.clone();
        questions.spawn(async move { ask(interface, GROUP, &hosts, WAITS).await });
    }
    let mut cameras = BTreeMap::new();
    while let Some(result) = questions.join_next().await {
        match result {
            Ok(Ok(found)) => cameras.extend(found),
            // The search by port still finds the cameras.
            Ok(Err(err)) => tracing::warn!(error = %err, "ONVIF discovery failed on a network"),
            Err(err) => tracing::warn!(error = %err, "ONVIF discovery stopped"),
        }
    }
    cameras
}

/// Sends the question to `target` from the network of `interface`, once before
/// each of `waits`, and collects the answers from `hosts`.
async fn ask(
    interface: Ipv4Addr,
    target: SocketAddrV4,
    hosts: &BTreeSet<Ipv4Addr>,
    waits: [Duration; 2],
) -> io::Result<BTreeMap<Ipv4Addr, Announcement>> {
    let socket = open_socket(interface)?;
    let question = question();
    let mut cameras = BTreeMap::new();
    let mut buffer = vec![0u8; MAX_ANSWER];
    for wait in waits {
        socket.send_to(question.as_bytes(), target).await?;
        let answers = collect(&socket, &mut buffer, hosts, &mut cameras);
        // It never ends by itself.
        let _ = tokio::time::timeout(wait, answers).await;
    }
    Ok(cameras)
}

/// Socket that sends to the network of `interface` only: the packets do not
/// cross routers.
fn open_socket(interface: Ipv4Addr) -> io::Result<UdpSocket> {
    use socket2::{Domain, Protocol, Socket, Type};

    let socket = Socket::new(Domain::IPV4, Type::DGRAM, Some(Protocol::UDP))?;
    socket.set_multicast_if_v4(&interface)?;
    socket.set_multicast_ttl_v4(1)?;
    socket.set_nonblocking(true)?;
    socket.bind(&SocketAddr::from((interface, 0)).into())?;
    UdpSocket::from_std(socket.into())
}

/// Reads answers forever, keeping the first one of each of `hosts`.
async fn collect(
    socket: &UdpSocket,
    buffer: &mut [u8],
    hosts: &BTreeSet<Ipv4Addr>,
    cameras: &mut BTreeMap<Ipv4Addr, Announcement>,
) {
    loop {
        match socket.recv_from(buffer).await {
            Ok((size, SocketAddr::V4(from))) if hosts.contains(from.ip()) => {
                let answer = String::from_utf8_lossy(&buffer[..size]);
                if let Some(announcement) = parse_answer(&answer) {
                    cameras.entry(*from.ip()).or_insert(announcement);
                }
            }
            Ok(_) => {}
            // Windows also reports here a packet that was refused.
            Err(_) => tokio::time::sleep(RETRY_PAUSE).await,
        }
    }
}

/// The WS-Discovery question for ONVIF video devices, with a new random id.
fn question() -> String {
    let random = || RandomState::new().build_hasher().finish();
    let (high, low) = (random(), random());
    format!(
        concat!(
            r#"<?xml version="1.0" encoding="UTF-8"?>"#,
            r#"<e:Envelope xmlns:e="http://www.w3.org/2003/05/soap-envelope""#,
            r#" xmlns:w="http://schemas.xmlsoap.org/ws/2004/08/addressing""#,
            r#" xmlns:d="http://schemas.xmlsoap.org/ws/2005/04/discovery""#,
            r#" xmlns:dn="http://www.onvif.org/ver10/network/wsdl"><e:Header>"#,
            r#"<w:MessageID>uuid:{:08x}-{:04x}-4{:03x}-8{:03x}-{:012x}</w:MessageID>"#,
            r#"<w:To>urn:schemas-xmlsoap-org:ws:2005:04:discovery</w:To>"#,
            r#"<w:Action>http://schemas.xmlsoap.org/ws/2005/04/discovery/Probe</w:Action>"#,
            r#"</e:Header><e:Body><d:Probe><d:Types>dn:NetworkVideoTransmitter</d:Types>"#,
            r#"</d:Probe></e:Body></e:Envelope>"#
        ),
        high >> 32,
        (high >> 16) & 0xffff,
        high & 0xfff,
        low >> 52,
        low & 0xffff_ffff_ffff,
    )
}

/// Reads an answer. `None` when it is not from an ONVIF device.
fn parse_answer(answer: &str) -> Option<Announcement> {
    let facts: Vec<&str> = element_text(answer, "Scopes")?
        .split_whitespace()
        .filter_map(|scope| strip_prefix_any_case(scope, SCOPE_PREFIX))
        .collect();
    if facts.is_empty() {
        return None;
    }
    let fact = |kind: &str| {
        facts
            .iter()
            .find_map(|fact| strip_prefix_any_case(fact, kind))
            .map(clean)
            .filter(|value| !value.is_empty())
    };
    let (name, model) = (fact("name/"), fact("hardware/"));
    let brand = [&name, &model, &fact("manufacturer/")]
        .into_iter()
        .flatten()
        .find_map(|text| brands::named_in(text));
    let name = match (name, model) {
        (Some(name), Some(model)) if !name.to_lowercase().contains(&model.to_lowercase()) => {
            Some(shorten(&format!("{name} {model}")))
        }
        (name, model) => name.or(model),
    };
    Some(Announcement { name, brand })
}

/// Text of the first element called `name`, whatever its namespace prefix.
fn element_text<'a>(xml: &'a str, name: &str) -> Option<&'a str> {
    let mut rest = xml;
    loop {
        let (_, tag) = rest.split_once('<')?;
        let (tag, after) = tag.split_once('>')?;
        let full_name = tag
            .split(|c: char| c.is_whitespace() || c == '/')
            .next()
            .unwrap_or_default();
        if full_name.rsplit(':').next() == Some(name) {
            return after.split('<').next();
        }
        rest = after;
    }
}

fn strip_prefix_any_case<'a>(text: &'a str, prefix: &str) -> Option<&'a str> {
    let start = text.get(..prefix.len())?;
    start
        .eq_ignore_ascii_case(prefix)
        .then(|| &text[prefix.len()..])
}

/// Makes a value of an answer safe to show: decoded, in one line, short, and
/// without characters that are invisible or change the direction of the text.
fn clean(value: &str) -> String {
    let visible: String = percent_decode(value)
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .filter(|c| {
            !matches!(c, '\u{200B}'..='\u{200F}' | '\u{2028}'..='\u{202E}' | '\u{2060}'..='\u{206F}' | '\u{FEFF}')
        })
        .collect();
    shorten(&visible.split_whitespace().collect::<Vec<_>>().join(" "))
}

fn shorten(name: &str) -> String {
    let short: String = name.chars().take(MAX_NAME).collect();
    short.trim_end().to_owned()
}

/// Decodes `%20` and the like; what is not a valid code stays as it is.
fn percent_decode(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        let digit = |offset: usize| {
            let digit = bytes.get(index + offset).copied().map(char::from)?;
            digit
                .to_digit(16)
                .and_then(|digit| u8::try_from(digit).ok())
        };
        match (bytes[index], digit(1), digit(2)) {
            (b'%', Some(high), Some(low)) => {
                decoded.push(high * 16 + low);
                index += 3;
            }
            (byte, ..) => {
                decoded.push(byte);
                index += 1;
            }
        }
    }
    String::from_utf8_lossy(&decoded).into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    fn answer(scopes: &str) -> String {
        format!(
            r#"<?xml version="1.0"?><SOAP-ENV:Envelope><SOAP-ENV:Body><d:ProbeMatches>
            <d:ProbeMatch><d:Types>dn:NetworkVideoTransmitter</d:Types>
            <d:Scopes MatchBy="x">{scopes}</d:Scopes>
            <d:XAddrs>http://198.51.100.9/onvif/device_service</d:XAddrs>
            </d:ProbeMatch></d:ProbeMatches></SOAP-ENV:Body></SOAP-ENV:Envelope>"#
        )
    }

    fn name_of(scopes: &str) -> Option<String> {
        parse_answer(&answer(scopes)).and_then(|found| found.name)
    }

    #[test]
    fn the_name_the_model_and_the_brand_are_read() {
        let found = parse_answer(&answer(
            "onvif://www.onvif.org/type/video_encoder onvif://www.onvif.org/location/country/x \
             onvif://www.onvif.org/name/HIKVISION%20DS-2CD2032 \
             onvif://www.onvif.org/hardware/DS-2CD2032",
        ))
        .expect("an ONVIF answer");
        // The model is not repeated.
        assert_eq!(found.name.as_deref(), Some("HIKVISION DS-2CD2032"));
        assert_eq!(found.brand.map(|brand| brand.name), Some("Hikvision"));

        let found = parse_answer(&answer(
            "ONVIF://www.onvif.org/name/TP-IPC onvif://www.onvif.org/hardware/C200",
        ))
        .expect("an ONVIF answer");
        assert_eq!(found.name.as_deref(), Some("TP-IPC C200"));
        assert!(found.brand.is_some_and(|brand| brand.main == "/stream1"));

        let unknown = parse_answer(&answer("onvif://www.onvif.org/type/video_encoder"));
        assert_eq!(unknown, Some(Announcement::default()));
    }

    #[test]
    fn other_devices_and_broken_answers_are_ignored() {
        // A printer, an empty list, and an answer cut in the middle.
        assert_eq!(parse_answer(&answer("http://printer.example/office")), None);
        assert_eq!(parse_answer(&answer("")), None);
        assert_eq!(parse_answer("<a><d:Scopes"), None);
        assert_eq!(parse_answer(""), None);
    }

    #[test]
    fn a_name_cannot_disturb_the_text_around_it() {
        let name = |value: &str| name_of(&format!("onvif://www.onvif.org/name/{value}"));
        assert_eq!(name("Front%0Adoor%00").as_deref(), Some("Front door"));
        // Right-to-left override and a zero-width space.
        assert_eq!(name("a%E2%80%AEb%E2%80%8Bc").as_deref(), Some("abc"));
        assert_eq!(name("100%25%zz%").as_deref(), Some("100%%zz%"));
        assert_eq!(name("%20%0D"), None);
        let long = name(&"x".repeat(500)).expect("a name");
        assert_eq!(long.chars().count(), MAX_NAME);
    }

    #[test]
    fn every_question_has_its_own_valid_id() {
        let id = |question: &str| {
            let id = element_text(question, "MessageID").expect("an id");
            id.strip_prefix("uuid:").expect("a uuid").to_owned()
        };
        let (first, second) = (id(&question()), id(&question()));
        assert_ne!(first, second);
        let parts: Vec<usize> = first.split('-').map(str::len).collect();
        assert_eq!(parts, [8, 4, 4, 4, 12]);
    }

    #[test]
    fn only_answers_from_the_expected_hosts_count() {
        let runtime = tokio::runtime::Runtime::new().expect("test runtime");
        let device = std::net::UdpSocket::bind("127.0.0.1:0").expect("a fake camera");
        let SocketAddr::V4(target) = device.local_addr().expect("address") else {
            panic!("not IPv4");
        };
        let questions = std::thread::spawn(move || {
            let mut buffer = vec![0u8; MAX_ANSWER];
            // Two searches, each one asking twice.
            (0..4)
                .map(|_| {
                    let (size, from) = device.recv_from(&mut buffer).expect("a question");
                    let garbage = device.send_to(b"\xff\xfe<", from);
                    garbage.expect("sent");
                    let reply = answer("onvif://www.onvif.org/name/Reolink%20Door");
                    device.send_to(reply.as_bytes(), from).expect("sent");
                    String::from_utf8_lossy(&buffer[..size]).into_owned()
                })
                .collect::<Vec<_>>()
        });
        let waits = [Duration::from_millis(200); 2];
        let search = |hosts: BTreeSet<Ipv4Addr>| {
            runtime
                .block_on(ask(Ipv4Addr::LOCALHOST, target, &hosts, waits))
                .expect("the search works")
        };
        let found = search(BTreeSet::from([Ipv4Addr::LOCALHOST]));
        assert_eq!(found.len(), 1);
        let camera = &found[&Ipv4Addr::LOCALHOST];
        assert_eq!(camera.name.as_deref(), Some("Reolink Door"));
        assert_eq!(camera.brand.map(|brand| brand.name), Some("Reolink"));
        // The same answer, from a device outside the network searched.
        assert!(search(BTreeSet::from([Ipv4Addr::new(10, 0, 0, 1)])).is_empty());

        let questions = questions.join().expect("the fake camera ends");
        assert!(questions
            .iter()
            .all(|question| question.contains("NetworkVideoTransmitter")));
    }

    proptest! {
        // Whatever a device sends, the name is short and has nothing invisible.
        #[test]
        fn property_answers_never_break_the_list(
            scopes in "(onvif://www\\.onvif\\.org/(name|hardware)/[^<>]{0,60} ?){0,4}",
            raw in any::<String>(),
        ) {
            let _ = parse_answer(&raw);
            if let Some(name) = name_of(&scopes) {
                prop_assert!(!name.is_empty() && name.chars().count() <= MAX_NAME);
                prop_assert!(!name.chars().any(char::is_control));
                prop_assert_eq!(name.trim(), name.as_str());
            }
        }

        #[test]
        fn property_encoded_names_come_back(name in "[a-zA-Z0-9çãéü&/%+._-]{1,30}") {
            let encoded: String = name.bytes().map(|byte| format!("%{byte:02X}")).collect();
            let scopes = format!("onvif://www.onvif.org/name/{encoded}");
            prop_assert_eq!(name_of(&scopes), Some(name));
        }
    }
}
