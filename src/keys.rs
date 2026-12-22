//! Keyboard helpers shared by the app's shortcuts and the dialogs.

use egui::{Context, Event, Key, TextEdit};

/// `key` went down in this frame, without modifiers. Unlike egui's
/// `key_pressed`, holding the key counts once: a held F5 would otherwise
/// reconnect the cameras over and over.
pub fn pressed_once(ctx: &Context, key: Key) -> bool {
    ctx.input(|input| {
        input.events.iter().any(|event| {
            matches!(
                event,
                Event::Key { key: pressed_key, pressed: true, repeat: false, modifiers, .. }
                    if *pressed_key == key && modifiers.is_none()
            )
        })
    })
}

/// Ctrl+S was pressed. Holding it counts once.
pub fn save_pressed(ctx: &Context) -> bool {
    ctx.input(|input| {
        input.events.iter().any(|event| {
            matches!(
                event,
                Event::Key { key: Key::S, pressed: true, repeat: false, modifiers, .. }
                    if modifiers.command_only()
            )
        })
    })
}

/// Ctrl+C was pressed to copy something other than text: with text selected in
/// the interface, the shortcut belongs to it.
pub fn copy_pressed(ctx: &Context) -> bool {
    ctx.input(|input| {
        input
            .events
            .iter()
            .any(|event| matches!(event, Event::Copy))
    }) && !egui::text_selection::LabelSelectionState::load(ctx).has_selection()
}

/// Enter was pressed as in "accept this dialog": in a text field or with
/// nothing focused. On a focused button or option, Enter belongs to it.
///
/// Call it before drawing the dialog: a text field gives up the focus when it
/// sees the key.
pub fn enter_accepts(ctx: &Context) -> bool {
    pressed_once(ctx, Key::Enter)
        && ctx
            .memory(|memory| memory.focused())
            .is_none_or(|id| TextEdit::load_state(ctx, id).is_some())
}

/// A key press for `RawInput::events`.
#[cfg(test)]
pub fn press(key: Key) -> Event {
    Event::Key {
        key,
        physical_key: None,
        pressed: true,
        repeat: false,
        modifiers: egui::Modifiers::NONE,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Runs one frame with `events` and returns what `read` saw in it.
    fn frame<T>(ctx: &Context, events: Vec<Event>, read: impl Fn(&Context) -> T) -> T {
        let mut result = None;
        let input = egui::RawInput {
            events,
            ..Default::default()
        };
        let _ = ctx.run(input, |ctx| result = Some(read(ctx)));
        result.expect("the frame ran")
    }

    #[test]
    fn a_held_key_counts_once() {
        let ctx = Context::default();
        let f5 = |ctx: &Context| pressed_once(ctx, Key::F5);
        assert!(frame(&ctx, vec![press(Key::F5)], f5));
        // Windows repeats the key while it is held.
        assert!(!frame(&ctx, vec![press(Key::F5)], f5));
        assert!(!frame(&ctx, vec![], f5));
    }

    #[test]
    fn a_key_with_a_modifier_is_another_shortcut() {
        let ctx = Context::default();
        let mut event = press(Key::Num1);
        if let Event::Key { modifiers, .. } = &mut event {
            *modifiers = egui::Modifiers::CTRL;
        }
        assert!(!frame(&ctx, vec![event], |ctx| pressed_once(
            ctx,
            Key::Num1
        )));
    }
}
