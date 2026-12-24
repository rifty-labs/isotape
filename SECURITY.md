# Security

**There is no release of isotape yet.** Nothing is published on npm. The newest code is on the branch `main`, and holes are
mended there.

## Report a hole in private

Please do not open an issue for a new hole: everybody can read issues. On the page of this repository, open the tab with the
shield, **Security and quality**, and choose **Report a vulnerability**. Say what a program can do and how to see it; a
small program that shows it helps most. The report is not public: GitHub shows it to you, to those who run
this repository and to people they ask for help.

If you do not see that button, private reports are not switched on yet. Then open an issue that asks us to do that, and
write nothing about the hole. Send the report when the button is there.

## What counts as a hole

A way for a program to do what [the README](README.md#what-isotape-protects-against) says it cannot; the weaknesses we know
of are [open issues](https://github.com/rifty-labs/isotape/issues), so please look there first.

A hole in V8 itself is best reported [to Chromium](https://www.chromium.org/Home/chromium-security/reporting-security-bugs/),
which mends V8. isotape gets the fix [with a new version of V8](README.md#when-v8-has-a-hole).
