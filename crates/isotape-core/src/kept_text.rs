use std::sync::{Arc, Mutex, MutexGuard, PoisonError, Weak};

use crate::malloc;
use crate::process::Known;
use crate::snapshot::Snapshot;
use crate::text::Text;

/// The source text of a module that programs run again and again, and what V8 compiled of it.
///
/// Runs that are given the same `KeptText`, or a clone of it, share the compiled form. It is made after
/// the second of them that starts from the same state has come to a result, when the end of that run was
/// said already. So none is made for a program that runs once, and none waits for it. Once it is there, V8
/// compiles only functions that were never called before. That a run came to a result is noted after its end was said, too:
/// if the second is over before that, one of the next runs makes the form.
///
/// The message `ended` of a run after which one is made says so, and [`Outlet::back`](crate::Outlet::back) comes when it is done.
/// Whoever counts what a tenant has at work counts the run until then.
///
/// V8 cannot be stopped while it makes a form. So one is made only if there are at most 16 MiB on the heap of the
/// program then, and at most 4 times the bytes of the text and 4 KiB are kept.
///
/// **Give each tenant one of their own.** A form is only for the tenant it was made for. Another one with the same
/// `KeptText` gets none, and could tell from that by time that somebody else runs this text. In the same way the runs of
/// one tenant can tell some of what the run did after which the form was made: which functions it called, and which of
/// them were at work when an error was made.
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
        let text = text.into();
        let form = Form {
            _known_text: Known::in_block(text.held(), text.of_block()),
            ..Form::default()
        };
        Self {
            text,
            form: Arc::new(Mutex::new(form)),
        }
    }
}

/// V8 does not find out whether a compiled form belongs to a text: it compares the length, and runs the other
/// program. So a form is never looked up. It hangs on its text, and only this module puts it there.
#[derive(Default)]
struct Form {
    /// Where the last run that came to a result without a form had started from.
    last: Option<Base>,
    kept: Option<(Base, Arc<[u8]>, Known)>,
    /// For the text.
    _known_text: Known,
    is_being_made: bool,
    /// It was too large, or V8 refused it. Another try would cost the same for nothing.
    is_given_up: bool,
}

impl Form {
    /// Whether to make one after a run from `base`.
    fn wants(&self, base: &Base) -> bool {
        // Also one from another state, as long as that is there. Or runs from two states could have forms made for
        // ever, each in place of the other.
        let has_one =
            (self.kept.as_ref()).is_some_and(|(from, ..)| from == base || from.is_there());
        let came_before = self.last.as_ref() == Some(base);
        came_before && !has_one && !self.is_being_made && !self.is_given_up
    }
}

/// Whom a form is for: programs of one tenant, in isolates that started from one state.
#[derive(Clone)]
pub(crate) struct Base {
    /// No bytes that the program of one tenant had a part in go into the program of another, whatever
    /// text they share.
    tenant: u32,
    /// V8's own state if `None`, or that of a setup. V8 refuses a form from another one. Holds no state, but its
    /// address, so that no other gets the same.
    state: Option<Weak<Vec<u8>>>,
}

impl Base {
    pub(crate) fn of(tenant: u32, snapshot: Option<&Snapshot>) -> Self {
        let state = snapshot.map(Snapshot::address);
        Self { tenant, state }
    }

    /// Whether a run can still start from it.
    fn is_there(&self) -> bool {
        (self.state.as_ref()).is_none_or(|state| state.strong_count() > 0)
    }
}

impl PartialEq for Base {
    fn eq(&self, other: &Self) -> bool {
        let is_same_state = match (&self.state, &other.state) {
            (Some(one), Some(other)) => Weak::ptr_eq(one, other),
            (None, None) => true,
            _ => false,
        };
        is_same_state && self.tenant == other.tenant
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
        let (made_from, bytes, _) = form.kept.as_ref()?;
        (made_from == base).then(|| bytes.clone())
    }

    /// Whether [`wants_form`](Self::wants_form) would say so now.
    pub(crate) fn may_want_form(&self, base: &Base) -> bool {
        self.lock().wants(base)
    }

    /// A run came to a result without a form, and none is made now.
    pub(crate) fn came(&self, base: &Base) {
        self.lock().last = Some(base.clone());
    }

    /// A run came to a result without a form. Whether to make one now: then [`keep`](Self::keep) has to follow.
    pub(crate) fn wants_form(&self, base: &Base) -> bool {
        let mut form = self.lock();
        let wants = form.wants(base);
        form.last = Some(base.clone());
        form.is_being_made |= wants;
        wants
    }

    /// `None` if V8 could not make it.
    pub(crate) fn keep(&self, base: &Base, bytes: Option<&[u8]>) {
        let most = self.text.bytes().len() * MOST_TIMES + SMALL_FORM;
        let bytes = bytes.filter(|bytes| bytes.len() <= most);
        // It stays longer than the program does.
        let bytes = malloc::uncounted(|| bytes.map(Arc::<[u8]>::from));
        let mut form = self.lock();
        form.is_being_made = false;
        form.is_given_up = bytes.is_none();
        // If there was another, its state is gone.
        form.kept = bytes.map(|bytes| {
            // An `Arc` has its two counts in the same block.
            let known = Known::in_block(bytes.len(), bytes.len() + 2 * size_of::<usize>());
            (base.clone(), bytes, known)
        });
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

    const OWN: Base = Base {
        tenant: 1,
        state: None,
    };

    fn other() -> (Arc<Vec<u8>>, Base) {
        let state = Arc::default();
        let base = Base {
            state: Some(Arc::downgrade(&state)),
            ..OWN
        };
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

    /// The process has many of them, and nobody else counts what is small.
    #[test]
    fn small_texts_and_forms_are_known() {
        const LARGE: usize = 64 * 1024;
        // The block of a form is larger by the counts of its `Arc`, and the allocator may know it for that alone.
        for (size, known_form) in [
            (1000, 1000),
            (LARGE - 17, LARGE - 17),
            (LARGE - 16, 0),
            (LARGE, 0),
        ] {
            let text = KeptText::from("a".repeat(size));
            text.keep(&OWN, Some(&vec![0; size]));
            // Of a text whose length is just below that it depends on how much room it was written into.
            let is_large = text.text.of_block() >= LARGE;
            assert!(if size == 1000 {
                !is_large
            } else {
                is_large || size < LARGE
            });
            let known = if is_large { 0 } else { size };
            let form = text.lock();
            let of_form = form.kept.as_ref().unwrap().2.bytes();
            assert_eq!([form._known_text.bytes(), of_form], [known, known_form]);
        }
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
    fn a_form_is_only_for_the_tenant_it_was_made_for() {
        let text = KeptText::from("1");
        let another = Base { tenant: 2, ..OWN };
        text.wants_form(&OWN);
        assert!(text.wants_form(&OWN));
        text.keep(&OWN, Some(b"form"));
        assert_eq!(text.form(&another), None);
        assert!(!text.wants_form(&another));
        assert!(!text.wants_form(&another));
        assert!(text.form(&OWN).is_some());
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
