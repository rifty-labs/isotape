//! Why a thread of V8's is lost, and the process with it.

/// Why the process has to end soon: a program [is lost](crate::Outlet::leaving), or an isolate that
/// [no run waited for](crate::keep_a_spare). A fixed list, so that whoever passes one on passes
/// on nothing a program could have written.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Lost {
    /// V8 needed memory inside one of its own functions, and the program's heap was full. Or it needed
    /// more [outside the heap](crate::Limits::heap_bytes) than the program may hold, or was told to stop and
    /// needed more than all programs together may hold. Or the program was told to stop, and went on filling its heap
    /// with what the others may need. Or there was no room for an isolate that no run waited for.
    OutOfMemory,
    /// V8 ends the process over an array longer than it can make, before it begins to make it.
    ArrayTooLong,
    /// The stack came to its end in a function of V8 that calls itself without a look at it.
    StackFull,
    /// It was told to stop, and its thread was not back in time.
    DidNotStop,
}

impl Lost {
    pub(crate) const ALL: [Self; 4] = [
        Self::OutOfMemory,
        Self::ArrayTooLong,
        Self::StackFull,
        Self::DidNotStop,
    ];

    /// A name for programs that read it, and after a colon the same in words. docs/protocol.md has the
    /// list.
    ///
    /// ```
    /// use isotape_core::Lost;
    ///
    /// assert_eq!(Lost::DidNotStop.reason(), "did-not-stop: a program did not stop when told");
    /// ```
    pub fn reason(self) -> &'static str {
        match self {
            Self::OutOfMemory => "out-of-memory: V8 had no memory left to go on",
            Self::ArrayTooLong => {
                "array-too-long: a program asked for an array longer than V8 can make"
            }
            Self::StackFull => "stack-full: a program filled the stack inside V8's own code",
            Self::DidNotStop => "did-not-stop: a program did not stop when told",
        }
    }

    pub(crate) fn name(self) -> &'static str {
        let reason = self.reason();
        reason.split_once(':').map_or(reason, |(name, _)| name)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_protocol_lists_every_reason() {
        let protocol = include_str!("../../../docs/protocol.md");
        for why in Lost::ALL {
            let row = format!("\n| `{}` | ", why.name());
            assert!(protocol.contains(&row), "{why:?}");
        }
    }
}
