//! Scripts of ours. One that many isolates need V8 compiles once for the process, see [`OwnScript::make_form`].

use std::sync::OnceLock;

use v8::script_compiler::Source;

use crate::counts;

/// A script whose result is a function.
pub(crate) struct OwnScript {
    /// What a stack trace calls it.
    name: &'static str,
    text: &'static str,
    /// What V8 has compiled of `text`, once for the process: in [`warm_up`](crate::warm_up), or else with the first isolate
    /// that is made ahead without a state. Until it is there, or if V8 does not take it, each isolate compiles the text, and
    /// nothing else is different.
    ///
    /// **V8 trusts what is in it.** It compares its own version and flags, the length of the text and the like, and then
    /// takes the bytes for code. Whoever could choose them would own the process. So:
    ///
    /// - [`make_form`](Self::make_form) is the only one who writes it: from our text, in an isolate in which no program has run.
    ///   A program in another isolate beside it could change the bytes only after it has broken out of its isolate, and then
    ///   it has the process anyway.
    /// - It is written once and never again. It does not come out of a file or a message, and does not leave the process.
    /// - The programs of all tenants read the same bytes. They are ordinary memory of the process, held here until it ends and
    ///   not on the heap of any isolate. V8 gets them for reading and copies what it needs to the heap of the isolate that asks.
    ///   No value of a program refers to them.
    form: OnceLock<Vec<u8>>,
}

impl OwnScript {
    pub(crate) const fn new(name: &'static str, text: &'static str) -> Self {
        Self {
            name,
            text,
            form: OnceLock::new(),
        }
    }

    /// Makes the form, if there is none. Only for an isolate in which no program has run, and no setup: a state brings what
    /// its setup has left. Only what has been called, or stands in brackets, is in the form. So `call` calls the rest of
    /// what each isolate will need.
    pub(crate) fn make_form<'s, 'i>(
        &self,
        scope: &mut v8::PinScope<'s, 'i>,
        call: impl FnOnce(&mut v8::PinScope<'s, 'i>, v8::Local<'s, v8::Function>) -> Option<()>,
    ) -> Option<()> {
        if self.form.get().is_some() {
            return Some(());
        }
        let script = self.compile(scope)?;
        let function = run(scope, script)?;
        call(scope, function)?;
        let form = counts::script_form(&script)?;
        // Another isolate may have been faster.
        let _ = self.form.set(form.to_vec());
        counts::own_form_made();
        Some(())
    }

    pub(crate) fn function<'s>(
        &self,
        scope: &mut v8::PinScope<'s, '_>,
    ) -> Option<v8::Local<'s, v8::Function>> {
        let script = self.compile(scope)?;
        run(scope, script)
    }

    fn compile<'s>(
        &self,
        scope: &mut v8::PinScope<'s, '_>,
    ) -> Option<v8::Local<'s, v8::UnboundScript>> {
        let text = v8::String::new(scope, self.text)?;
        let name = v8::String::new(scope, self.name)?.into();
        let origin =
            v8::ScriptOrigin::new(scope, name, 0, 0, false, 0, None, false, false, false, None);
        match self.form.get() {
            Some(form) => {
                let form = v8::CachedData::new(form);
                let mut source = Source::new_with_cached_data(text, Some(&origin), form);
                counts::script_from_a_form(scope, &mut source)
            }
            None => counts::unbound_script(scope, &mut Source::new(text, Some(&origin))),
        }
    }
}

fn run<'s>(
    scope: &mut v8::PinScope<'s, '_>,
    script: v8::Local<v8::UnboundScript>,
) -> Option<v8::Local<'s, v8::Function>> {
    let result = script.bind_to_current_context(scope).run(scope)?;
    result.try_cast().ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::run::tests::is_alone;

    #[test]
    fn a_form_that_v8_refuses_costs_a_compile_and_no_run() {
        if !is_alone("own_script::tests::a_form_that_v8_refuses_costs_a_compile_and_no_run") {
            return;
        }
        let in_context = |body: &mut dyn FnMut(&mut v8::PinScope<'_, '_>)| {
            let isolate = &mut counts::isolate(v8::CreateParams::default());
            v8::scope!(let scope, isolate);
            let context = counts::context(scope);
            body(&mut v8::ContextScope::new(scope, context));
        };
        let new = || OwnScript::new("ours", "(() => { const two = 2; return () => two; })()");
        let gives_two = |script: &OwnScript| {
            in_context(&mut |scope| {
                let undefined = v8::undefined(scope).into();
                let function = script.function(scope).unwrap();
                let value = function.call(scope, undefined, &[]).unwrap();
                assert_eq!(value.int32_value(scope), Some(2));
            });
        };
        let [good, bad] = [new(), new()];
        let make = |script: &OwnScript| {
            in_context(&mut |scope| script.make_form(scope, |_, _| Some(())).unwrap());
        };
        make(&good);
        let before = counts::counts();
        gives_two(&good);
        let after = counts::counts();
        assert_eq!(after.own_forms_used - before.own_forms_used, 1);
        assert_eq!(after.compiles, before.compiles);

        // The version of V8 that made it is in the second word. The rest is right, so that no harm is done if it is taken.
        let mut form = good.form.get().unwrap().clone();
        form[4] ^= 1;
        bad.form.set(form.clone()).unwrap();
        let before = counts::counts();
        gives_two(&bad);
        let after = counts::counts();
        assert_eq!(after.own_forms_refused - before.own_forms_refused, 1);
        assert_eq!(after.own_forms_used, before.own_forms_used);
        assert_eq!(after.compiles - before.compiles, 1);
        // Nothing takes the place of a form that is there.
        make(&bad);
        assert_eq!(bad.form.get(), Some(&form));
    }
}
