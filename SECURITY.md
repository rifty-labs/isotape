# Security

**There is no release of isotape yet.** Nothing is published on npm. The newest code is on the branch `main`, and holes are
mended there.

## Report a hole

Everybody can read the issues here, and there is no private form. So please do it in two steps:

1. [Open an issue](https://github.com/rifty-labs/isotape/issues/new) that says only that you have found a hole, and in which
   part of isotape: for example the sandbox, a limit, or what goes between the service and a worker. Write nothing about how
   it works, and add no program that shows it.
2. We answer there how to send us the rest. The rest is what a program can do and how to see it; a small program that shows
   it helps most. It does not go into the issue.

## What counts as a hole

A way for a program to do what [the README](README.md#what-isotape-protects-against) says it cannot; the weaknesses we know
of are [open issues](https://github.com/rifty-labs/isotape/issues), so please look there first.

A hole in V8 itself is best reported [to Chromium](https://www.chromium.org/Home/chromium-security/reporting-security-bugs/),
which mends V8. isotape gets the fix [with a new version of V8](README.md#when-v8-has-a-hole).
