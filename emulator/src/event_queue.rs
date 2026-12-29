//! What the player does, on its way to the game.
//!
//! In a slow game a whole tap or key press can fit between two frames. Code
//! that looks once per frame at which keys are down would never see it. So a
//! release waits until the game had a frame with the button down, and what
//! comes after it waits as well, to stay in order.

use ruffle_core::events::{KeyDescriptor, MouseButton, PlayerEvent};
use std::time::{Duration, Instant};

/// Longest wait, for a game that runs no frames.
const LIMIT: Duration = Duration::from_millis(400);

#[derive(Clone, Copy, PartialEq)]
enum Button {
    Mouse(MouseButton),
    Key(KeyDescriptor),
}

#[derive(Default)]
pub struct EventQueue {
    events: Vec<PlayerEvent>,
    /// What was pressed in frame `pressed_in`.
    pressed: Vec<Button>,
    pressed_in: u64,
    waiting: Option<Instant>,
}

impl EventQueue {
    pub fn push(&mut self, event: PlayerEvent) {
        self.events.push(event);
    }

    /// The events that the game gets now, after `frame` frames. `all`: also
    /// those that would wait.
    pub fn take(&mut self, frame: u64, all: bool) -> Vec<PlayerEvent> {
        let all = all || self.waiting.is_some_and(|since| since.elapsed() > LIMIT);
        if self.pressed_in != frame {
            self.pressed_in = frame;
            self.pressed.clear();
        }
        let mut count = 0;
        for event in &self.events {
            match event {
                PlayerEvent::MouseDown { button, .. } => self.pressed.push(Button::Mouse(*button)),
                PlayerEvent::KeyDown { key } => self.pressed.push(Button::Key(*key)),
                PlayerEvent::MouseUp { button, .. } if !all && self.pressed.contains(&Button::Mouse(*button)) => break,
                PlayerEvent::KeyUp { key } if !all && self.pressed.contains(&Button::Key(*key)) => break,
                _ => {}
            }
            count += 1;
        }
        let rest = self.events.split_off(count);
        self.waiting = if rest.is_empty() { None } else { self.waiting.or_else(|| Some(Instant::now())) };
        std::mem::replace(&mut self.events, rest)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tap() -> [PlayerEvent; 2] {
        let (x, y, button) = (5.0, 5.0, MouseButton::Left);
        [PlayerEvent::MouseDown { x, y, button, index: None }, PlayerEvent::MouseUp { x, y, button }]
    }

    #[test]
    fn a_release_waits_for_a_frame() {
        let mut q = EventQueue::default();
        tap().into_iter().chain(tap()).for_each(|e| q.push(e));
        assert_eq!(q.take(1, false).len(), 1);
        assert_eq!(q.take(1, false).len(), 0);
        assert_eq!(q.take(2, false).len(), 2);
        assert_eq!(q.take(3, false).len(), 1);
        assert_eq!(q.take(3, false).len(), 0);
    }

    #[test]
    fn nothing_waits_when_all_is_asked_for() {
        let mut q = EventQueue::default();
        tap().into_iter().for_each(|e| q.push(e));
        assert_eq!(q.take(1, true).len(), 2);
        assert_eq!(q.take(1, false).len(), 0);
    }
}
