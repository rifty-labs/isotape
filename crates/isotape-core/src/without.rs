//! THROWAWAY, never merged: protections that a measurement switches off, by the variable `ISOTAPE_WITHOUT` with their
//! names and commas between. Read once, before anything is protected.

use std::sync::Once;
use std::sync::atomic::{AtomicU32, Ordering};

macro_rules! parts {
    ($($name:ident = $text:literal,)*) => {
        #[derive(Clone, Copy, PartialEq, Eq)]
        pub enum Part { $($name,)* }
        const PARTS: &[(&str, Part)] = &[$(($text, Part::$name),)*];
    };
}
parts! {
    Lock = "lock",
    Malloc = "malloc",
    Heap = "heap",
    Pages = "pages",
    Code = "code",
    Wrappers = "wrappers",
    Watchdog = "watchdog",
    Looks = "looks",
    Bound = "bound",
    Checker = "checker",
}

pub const VARIABLE: &str = "ISOTAPE_WITHOUT";

static OFF: AtomicU32 = AtomicU32::new(0);

/// Has to come before the environment is wiped.
pub fn read() {
    static READ: Once = Once::new();
    READ.call_once(|| {
        let Ok(names) = std::env::var(VARIABLE) else {
            return;
        };
        for name in names.split(',').filter(|name| !name.is_empty()) {
            let part = PARTS.iter().find(|(known, _)| *known == name);
            let (_, part) = part.unwrap_or_else(|| panic!("{VARIABLE} names no part {name}"));
            OFF.fetch_or(1 << *part as u32, Ordering::Relaxed);
        }
    });
}

#[inline]
pub fn is_off(part: Part) -> bool {
    OFF.load(Ordering::Relaxed) & 1 << part as u32 != 0
}
