//! Select the destination for *routine* user-image startup messages.
//! Faults, W^X warnings, failed stack checks and fatal messages bypass this policy.

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Progress {
    Console,
    Serial,
}

impl Progress {
    pub(crate) fn for_spawn(name: &str, args: &[&str], desktop: bool) -> Self {
        if desktop && name == "m2_llm_worker" && args.first() == Some(&"par") {
            Self::Serial
        } else {
            Self::Console
        }
    }

    pub(crate) fn guard(self, ok: bool) -> Self {
        if ok {
            self
        } else {
            Self::Console
        }
    }
}
