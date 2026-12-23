//! The core of isotape. The only crate that depends on `v8`.

/// The version of the V8 this build is linked with.
///
/// ```
/// println!("V8 {}", isotape_core::v8_version()); // V8 15.8.62.23-rusty
/// ```
pub fn v8_version() -> &'static str {
    v8::V8::get_version()
}

#[cfg(test)]
mod tests {
    #[test]
    fn v8_runs_javascript() {
        v8::V8::initialize_platform(v8::new_default_platform(0, false).make_shared());
        v8::V8::initialize();

        let isolate = &mut v8::Isolate::new(v8::CreateParams::default());
        v8::scope!(let scope, isolate);
        let context = v8::Context::new(scope, Default::default());
        let scope = &mut v8::ContextScope::new(scope, context);

        let source = v8::String::new(scope, "[1, 2, 3].map((n) => n * 2).join()").unwrap();
        let script = v8::Script::compile(scope, source, None).unwrap();
        let result = script.run(scope).unwrap();

        assert_eq!(result.to_rust_string_lossy(scope), "2,4,6");
    }
}
