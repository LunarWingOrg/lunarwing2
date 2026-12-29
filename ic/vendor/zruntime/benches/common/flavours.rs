//! Timing both flavours of the event, the channels and the locks with the same code: the flavour
//! for the tasks of one thread, at the root of the crate, and the one that threads can share, in
//! its `sync` module. What has two flavours has the same path from either.

/// Writes the items that follow once per flavour: in a module `local`, where `flavour` is the root
/// of the crate, and in a module `sync`, where it is the crate's `sync` module.
macro_rules! in_both_flavours {
    ($($item:item)*) => {
        /// With what is for the tasks of one thread.
        pub mod local {
            use zruntime as flavour;

            use super::*;

            $($item)*
        }

        /// With what threads can share.
        pub mod sync {
            use zruntime::sync as flavour;

            use super::*;

            $($item)*
        }
    };
}

pub(crate) use in_both_flavours;
