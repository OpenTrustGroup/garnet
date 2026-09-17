#![allow(unused_macros)]

// Generates the inherent constants/methods and bitwise-operator impls shared by
// both bitflags! forms. Internal; not part of the public surface.
#[macro_export]
#[doc(hidden)]
macro_rules! __bitflags_methods {
    (
        $name:ident: $ty:ty {
            $(
                $(#[$const_attr:meta])*
                const $const_name:ident = $const_value:expr;
            )*
        }
    ) => {
        #[allow(missing_docs)]
        impl $name {
            $(
                $(#[$const_attr])*
                pub const $const_name: $name = $name { bits: $const_value };
            )*

            pub const fn empty() -> $name {
                $name { bits: 0 }
            }

            pub const fn all() -> $name {
                $name { bits: 0 $( | $const_value )* }
            }

            pub const fn bits(self) -> $ty {
                self.bits
            }

            pub const fn from_bits(bits: $ty) -> Option<$name> {
                Some($name { bits })
            }

            pub const fn from_bits_truncate(bits: $ty) -> $name {
                $name { bits }
            }

            pub const fn from_bits_const(bits: $ty) -> Option<$name> {
                Some($name { bits })
            }

            pub const fn contains(self, other: $name) -> bool {
                (self.bits & other.bits) == other.bits
            }

            pub const fn is_empty(self) -> bool {
                self.bits == 0
            }

            pub const fn union(self, other: $name) -> $name {
                $name { bits: self.bits | other.bits }
            }

            pub fn set(&mut self, other: $name, value: bool) {
                if value {
                    self.bits |= other.bits;
                } else {
                    self.bits &= !other.bits;
                }
            }
        }

        impl core::ops::BitOr for $name {
            type Output = $name;

            fn bitor(self, rhs: $name) -> $name {
                $name { bits: self.bits | rhs.bits }
            }
        }

        impl core::ops::BitOrAssign for $name {
            fn bitor_assign(&mut self, rhs: $name) {
                self.bits |= rhs.bits;
            }
        }

        impl core::ops::BitAnd for $name {
            type Output = $name;

            fn bitand(self, rhs: $name) -> $name {
                $name { bits: self.bits & rhs.bits }
            }
        }

        impl core::ops::BitAndAssign for $name {
            fn bitand_assign(&mut self, rhs: $name) {
                self.bits &= rhs.bits;
            }
        }

        impl core::ops::Sub for $name {
            type Output = $name;

            fn sub(self, rhs: $name) -> $name {
                $name { bits: self.bits & !rhs.bits }
            }
        }
    };
}

#[macro_export]
macro_rules! bitflags {
    // Form with an explicit `#[derive(...)]`, matching the modern bitflags crate:
    // the caller's derives are applied and no traits are generated implicitly, so
    // ported code can keep upstream's `#[derive(...)] pub struct ...` verbatim.
    // This arm must precede the derive-less arm below, whose `$(#[$attr])*` would
    // otherwise swallow the `#[derive(...)]` and re-emit it alongside a generated
    // derive, producing conflicting impls.
    (
        #[derive($($derive:path),* $(,)?)]
        $(#[$attr:meta])*
        pub struct $name:ident: $ty:ty {
            $($body:tt)*
        }
    ) => {
        #[derive($($derive),*)]
        $(#[$attr])*
        #[repr(transparent)]
        #[allow(missing_docs)]
        pub struct $name {
            pub bits: $ty,
        }

        $crate::__bitflags_methods!($name: $ty { $($body)* });
    };

    // Form without a derive (used by the ported FIDL runtime): generate the
    // common trait set and a hex Debug impl, as the real bitflags 1.x did.
    (
        $(#[$attr:meta])*
        pub struct $name:ident: $ty:ty {
            $($body:tt)*
        }
    ) => {
        $(#[$attr])*
        #[derive(Default, Copy, Clone, Eq, PartialEq, Ord, PartialOrd, Hash)]
        #[repr(transparent)]
        // allow(missing_docs): the field/methods below are generated; consumers
        // may compile under #![deny(missing_docs)] (e.g. the ported FIDL crate).
        #[allow(missing_docs)]
        pub struct $name {
            // Public field named `bits` to match the real `bitflags` crate, which
            // the ported FIDL runtime accesses directly (e.g. `flags.bits`). The
            // `bits()` method below is kept as well; a field and an inherent
            // method may share a name.
            pub bits: $ty,
        }

        impl core::fmt::Debug for $name {
            fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
                write!(f, concat!(stringify!($name), "({:#x})"), self.bits)
            }
        }

        $crate::__bitflags_methods!($name: $ty { $($body)* });
    };
}

#[cfg(test)]
mod tests {
    bitflags! {
        pub struct TestFlags: u32 {
            const READ = 0x1;
            const WRITE = 0x2;
            const EXECUTE = 0x4;
        }
    }

    // The explicit-derive form: the caller supplies its own trait set (and Debug),
    // as ported code does to stay verbatim with upstream.
    bitflags! {
        #[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
        pub struct DerivedFlags: u32 {
            const A = 0x1;
            const B = 0x2;
        }
    }

    #[test]
    fn combines_and_queries_flags() {
        let mut flags = TestFlags::READ | TestFlags::WRITE;

        assert!(flags.contains(TestFlags::READ));
        assert!(flags.contains(TestFlags::WRITE));
        assert!(!flags.contains(TestFlags::EXECUTE));
        assert_eq!(flags.bits(), 0x3);

        flags |= TestFlags::EXECUTE;
        assert_eq!(flags.bits(), 0x7);

        flags &= TestFlags::READ | TestFlags::EXECUTE;
        assert_eq!(flags.bits(), 0x5);

        let flags = flags - TestFlags::READ;
        assert_eq!(flags.bits(), 0x4);
    }

    #[test]
    fn constructs_empty_and_truncated_values() {
        assert!(TestFlags::empty().is_empty());
        assert_eq!(TestFlags::from_bits(0x8).unwrap().bits(), 0x8);
        assert_eq!(TestFlags::from_bits_truncate(0x9).bits(), 0x9);
        assert_eq!(TestFlags::from_bits_const(0xa).unwrap().bits(), 0xa);
        assert_eq!(format!("{:?}", TestFlags::WRITE), "TestFlags(0x2)");
    }

    #[test]
    fn derive_form_uses_caller_traits() {
        let flags = DerivedFlags::A | DerivedFlags::B;
        assert_eq!(flags.bits(), 0x3);
        // The caller's #[derive(Debug)] is used (the derive-less hex impl is not
        // emitted on this arm).
        assert_eq!(format!("{:?}", DerivedFlags::A), "DerivedFlags { bits: 1 }");
        assert_eq!(DerivedFlags::default(), DerivedFlags::empty());
    }
}
