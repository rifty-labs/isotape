use std::sync::{Arc, Mutex, MutexGuard, PoisonError, Weak};

use crate::malloc;
use crate::snapshot::Snapshot;
use crate::text::Text;

/// The source text of a module that programs run again and again, and what V8 compiled of it.
///
/// Runs that are given the same `KeptText`, or a clone of it, share the compiled form. It is made after
/// the second of them that starts from the same state has come to a result, when the end of that run was
/// said already. So a program that runs once pays nothing, and none waits for it. From then on V8
/// compiles only functions that were never called before.
///
/// **Never give one to programs of two tenants.** The time of a run tells whether the form was there, and which
/// functions had been called when it was made.
///
/// ```
/// use isotape_core::{KeptText, Program};
///
/// let code = KeptText::from("export default (x) => x + 1");
/// let first = Program::new(code.clone());
/// let second = Program::new(code);
/// # let _ = (first, second);
/// ```
#[derive(Clone)]
pub struct KeptText {
    text: Text,
    form: Arc<Mutex<Form>>,
}

impl<T: Into<Text>> From<T> for KeptText {
    fn from(text: T) -> Self {
        Self {
            text: text.into(),
            form: Arc::default(),
        }
    }
}

/// V8 does not find out whether a compiled form belongs to a text: it compares the length, and runs the other
/// program. So a form is never looked up. It hangs on its text, and only this module puts it there.
#[derive(Default)]
struct Form {
    /// Where the last run that came to a result without a form had started from.
    last: Option<Base>,
    kept: Option<(Base, Arc<[u8]>)>,
    is_being_made: bool,
    /// It was too large, or V8 refused it. Another try would cost the same for nothing.
    is_given_up: bool,
}

/// What an isolate started from: V8's own state, or that of a setup. V8 refuses a form from another one.
/// Holds no state, but its address, so that no other gets the same.
#[derive(Clone)]
pub(crate) struct Base(Option<Weak<Vec<u8>>>);

impl Base {
    pub(crate) fn of(snapshot: Option<&Snapshot>) -> Self {
        Self(snapshot.map(Snapshot::address))
    }

    /// Whether a run can still start from it.
    fn is_there(&self) -> bool {
        (self.0.as_ref()).is_none_or(|state| state.strong_count() > 0)
    }
}

impl PartialEq for Base {
    fn eq(&self, other: &Self) -> bool {
        match (&self.0, &other.0) {
            (Some(one), Some(other)) => Weak::ptr_eq(one, other),
            (None, None) => true,
            _ => false,
        }
    }
}

/// A form has up to this many times the bytes of its text, and [`SMALL_FORM`] on top. When all functions of a
/// program were called, about 3 times is usual; a text of nothing but tiny functions gets to 22.
const MOST_TIMES: usize = 4;
const SMALL_FORM: usize = 4096;

impl KeptText {
    pub(crate) fn text(&self) -> &Text {
        &self.text
    }

    fn lock(&self) -> MutexGuard<'_, Form> {
        self.form.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The same for clones of this one only, for as long as it is kept.
    pub(crate) fn address(&self) -> *const () {
        Arc::as_ptr(&self.form).cast()
    }

    pub(crate) fn form(&self, base: &Base) -> Option<Arc<[u8]>> {
        let form = self.lock();
        let (made_from, bytes) = form.kept.as_ref()?;
        (made_from == base).then(|| bytes.clone())
    }

    /// A run came to a result without a form. Whether to make one now: then [`keep`](Self::keep) has to follow.
    pub(crate) fn wants_form(&self, base: &Base) -> bool {
        let mut form = self.lock();
        // Also one from another state, as long as that is there. Or runs from two states could have forms made for
        // ever, each in place of the other.
        let has_one = (form.kept.as_ref()).is_some_and(|(from, _)| from == base || from.is_there());
        let came_before = form.last.as_ref() == Some(base);
        form.last = Some(base.clone());
        let wants = came_before && !has_one && !form.is_being_made && !form.is_given_up;
        form.is_being_made |= wants;
        wants
    }

    /// `None` if V8 could not make it.
    pub(crate) fn keep(&self, base: &Base, bytes: Option<&[u8]>) {
        let most = self.text.bytes().len() * MOST_TIMES + SMALL_FORM;
        let bytes = bytes.filter(|bytes| bytes.len() <= most);
        // It stays longer than the program does.
        let bytes = malloc::uncounted(|| bytes.map(Arc::from));
        let mut form = self.lock();
        form.is_being_made = false;
        match bytes {
            Some(bytes) => form.kept = Some((base.clone(), bytes)),
            None => form.is_given_up = true,
        }
    }

    /// V8 did not take the form, and compiled the text as if there were none.
    pub(crate) fn was_refused(&self) {
        let mut form = self.lock();
        form.kept = None;
        form.is_given_up = true;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const OWN: Base = Base(None);

    fn other() -> (Arc<Vec<u8>>, Base) {
        let state = Arc::default();
        let base = Base(Some(Arc::downgrade(&state)));
        (state, base)
    }

    #[test]
    fn a_form_is_made_once_a_text_came_twice() {
        let text = KeptText::from("1");
        assert!(!text.wants_form(&OWN));
        assert!(text.wants_form(&OWN));
        // It is being made.
        assert!(!text.wants_form(&OWN));
        text.keep(&OWN, Some(b"form"));
        assert!(!text.wants_form(&OWN));
        assert_eq!(text.clone().form(&OWN).as_deref(), Some(&b"form"[..]));
        // The same text a second time has nothing of the first.
        assert_eq!(KeptText::from("1").form(&OWN), None);
    }

    #[test]
    fn a_form_is_only_for_the_state_it_was_made_from() {
        let text = KeptText::from("1");
        let ((_one, one), (two_is_there, two)) = (other(), other());
        // Turns between two states never make one.
        for _ in 0..3 {
            assert!(!text.wants_form(&one));
            assert!(!text.wants_form(&two));
        }
        assert!(text.wants_form(&two));
        text.keep(&two, Some(b"two"));
        assert_eq!(text.form(&one), None);
        assert_eq!(text.form(&OWN), None);
        assert!(text.form(&two).is_some());
        // Nobody takes its place while the other state is there.
        for _ in 0..3 {
            assert!(!text.wants_form(&one));
        }
        assert!(text.form(&two).is_some());
        drop(two_is_there);
        assert!(text.wants_form(&one));
        text.keep(&one, Some(b"one"));
        assert_eq!(text.form(&two), None);
        assert!(text.form(&one).is_some());
    }

    #[test]
    fn a_form_that_is_too_large_or_refused_is_not_tried_again() {
        let most = MOST_TIMES + SMALL_FORM;
        for (size, fits) in [(most, true), (most + 1, false)] {
            let text = KeptText::from("1");
            text.wants_form(&OWN);
            assert!(text.wants_form(&OWN));
            text.keep(&OWN, Some(&vec![0; size]));
            assert_eq!(text.form(&OWN).is_some(), fits);
            if fits {
                text.was_refused();
                assert_eq!(text.form(&OWN), None);
            }
            assert!(!text.wants_form(&OWN));
        }
    }
}
