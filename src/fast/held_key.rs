// Added for parasol (PAR-100).
//! Lets the input method go only with the key that ends a text field.
//!
//! KWin hands each key to the input method first, which returns those it has no
//! use for. What it returns once the text input is off goes nowhere. When that
//! is the release of a key, KWin takes the key for held from then on, and sends
//! nothing as it goes down again. Enter in an address or Escape in a search end
//! the field while they are down, so the text input goes off as they come up.
//!
//! A key that goes down meanwhile is not for that field, and an input method
//! that began to compose with it would keep it, so neither waits any longer.

/// The key that went down last, by its evdev code, until it comes up.
#[derive(Default)]
pub(crate) struct HeldKey {
    key: Option<u32>,
    /// The text input is to go off once this one is no longer in the way.
    is_waited_for: bool,
}

impl HeldKey {
    pub(crate) fn press(&mut self, key: u32) {
        self.key = Some(key);
    }

    /// Returns whether the text input waited for this.
    pub(crate) fn release(&mut self, key: u32) -> bool {
        self.key == Some(key) && self.give_up()
    }

    /// Forgets the key. Returns whether the text input waited for it.
    pub(crate) fn give_up(&mut self) -> bool {
        self.key = None;
        std::mem::take(&mut self.is_waited_for)
    }

    /// The text input is to go off. Returns whether it has to wait.
    pub(crate) fn wait(&mut self) -> bool {
        self.is_waited_for = self.key.is_some();
        self.is_waited_for
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ENTER: u32 = 28;
    const A: u32 = 30;

    #[test]
    fn the_text_input_waits_for_the_key_that_is_down() {
        let mut held = HeldKey::default();
        assert!(!held.wait(), "nothing is down");
        held.press(ENTER);
        assert!(held.wait());
        assert!(held.wait(), "asked again as the next frame is drawn");
        assert!(held.release(ENTER));
        assert!(!held.wait());
    }

    #[test]
    fn nothing_waits_for_a_key_unless_asked_to() {
        let mut held = HeldKey::default();
        held.press(ENTER);
        assert!(!held.release(ENTER));
        assert!(!held.release(ENTER), "its press went elsewhere");
    }

    #[test]
    fn only_the_last_key_is_waited_for() {
        let mut held = HeldKey::default();
        held.press(A);
        held.press(ENTER);
        assert!(!held.release(A));
        assert!(held.wait());
        assert!(!held.release(A));
        assert!(held.release(ENTER));
    }

    #[test]
    fn the_next_key_ends_the_wait() {
        let mut held = HeldKey::default();
        held.press(ENTER);
        assert!(held.wait());
        assert!(held.give_up());
        held.press(A);
        assert!(!held.release(ENTER));
        assert!(!held.release(A));
    }
}
