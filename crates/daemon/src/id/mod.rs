//! The identity registry: one prefix per entity kind, one alphabet per kind,
//! one validator.
//!
//! An id says what it names: `ses-…` is a session, `log-…` is a log record. The
//! prefix is part of every id on the wire, in a file name and in a log line, so
//! an id is never ambiguous about the table it belongs to.
//!
//! Human-facing kinds use Crockford base32 (`0-9`, `A-Z` without `I`, `L`, `O`,
//! `U`): `0`/`O` and `1`/`I` cannot be confused when an id is read, typed or
//! pasted, and uppercase-only ids survive the case-insensitive file systems this
//! machine may store sessions on. Log ids use the full mixed-case alphanumerics
//! because their volume is orders of magnitude higher and no human types them.
//!
//! Entropy comes from `uuid` v4, which draws 122 random bits from the OS CSPRNG
//! per value. Nothing is derived from a clock: two ids minted in the same
//! millisecond are independent, and ordering comes from `createdAt`/`updatedAt`,
//! never from the id. Lengths are chosen against the birthday bound for the
//! volume each kind sees (a machine holds thousands of sessions but can write
//! billions of log lines).
//!
//! Turn ids, tool-call ids and idempotency keys stay outside the registry: the
//! first two are internal and the last must keep full entropy.

/// Crockford base32: digits plus the letters that cannot be mistaken for them.
const CROCKFORD: &[u8] = b"0123456789ABCDEFGHJKMNPQRSTVWXYZ";
/// The full alphanumerics, for ids no human reads.
const ALNUM: &[u8] = b"0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz";

/// One registered kind: its prefix, its alphabet and the length of the random
/// part.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Kind {
    prefix: &'static str,
    alphabet: &'static [u8],
    len: usize,
}

impl Kind {
    /// A fresh id for this kind, e.g. `ses-CAFEBABE1`.
    pub fn mint(&self) -> String {
        format!("{}-{}", self.prefix, self.random_part())
    }

    /// Whether `value` is an id of this kind. The only validator: a value that
    /// passes for this kind cannot pass for another (the prefixes are unique and
    /// the check anchors on the prefix).
    pub fn matches(&self, value: &str) -> bool {
        let Some(rest) = value
            .strip_prefix(self.prefix)
            .and_then(|rest| rest.strip_prefix('-'))
        else {
            return false;
        };
        rest.len() == self.len && rest.bytes().all(|byte| self.alphabet.contains(&byte))
    }

    fn random_part(&self) -> String {
        let mut out = String::with_capacity(self.len);
        let mut bytes = *uuid::Uuid::new_v4().as_bytes();
        let mut cursor = bytes.len();
        // Rejection sampling keeps the alphabet unbiased: 256 is a multiple of
        // 32, so Crockford needs none, while the 62-symbol alphabet rejects the
        // top eight byte values.
        let limit = 256u16 - (256u16 % self.alphabet.len() as u16);
        while out.len() < self.len {
            if cursor == bytes.len() {
                bytes = *uuid::Uuid::new_v4().as_bytes();
                cursor = 0;
            }
            let byte = bytes[cursor];
            cursor += 1;
            if (byte as u16) < limit {
                out.push(self.alphabet[byte as usize % self.alphabet.len()] as char);
            }
        }
        out
    }
}

/// A working conversation.
pub const SESSION: Kind = Kind {
    prefix: "ses",
    alphabet: CROCKFORD,
    len: 9,
};
/// One structured log record (the log system lands later; the shape is fixed
/// here so the first record cannot invent a different one).
pub const LOG: Kind = Kind {
    prefix: "log",
    alphabet: ALNUM,
    len: 16,
};
/// A device session minted by `login`.
pub const DEVICE: Kind = Kind {
    prefix: "dev",
    alphabet: CROCKFORD,
    len: 9,
};
/// A workspace record an attachment binds to.
pub const WORKSPACE: Kind = Kind {
    prefix: "wsk",
    alphabet: CROCKFORD,
    len: 9,
};
/// A schedule definition.
pub const SCHEDULE: Kind = Kind {
    prefix: "sch",
    alphabet: CROCKFORD,
    len: 9,
};
/// A file attached to a message.
pub const ATTACHMENT: Kind = Kind {
    prefix: "att",
    alphabet: CROCKFORD,
    len: 9,
};
/// One approval request.
pub const APPROVAL: Kind = Kind {
    prefix: "apv",
    alphabet: CROCKFORD,
    len: 9,
};
/// One question put to the owner.
pub const QUESTION: Kind = Kind {
    prefix: "qst",
    alphabet: CROCKFORD,
    len: 9,
};
/// One durable ledger event.
pub const EVENT: Kind = Kind {
    prefix: "evt",
    alphabet: CROCKFORD,
    len: 9,
};
/// One inbox notification — human-typed when a `notif-` id is read out.
pub const NOTIF: Kind = Kind {
    prefix: "notif",
    alphabet: CROCKFORD,
    len: 9,
};
/// One user account — the id audit evidence and session ownership carry.
pub const USER: Kind = Kind {
    prefix: "usr",
    alphabet: CROCKFORD,
    len: 9,
};

/// Every registered kind, for the invariants below.
pub const ALL: [Kind; 11] = [
    SESSION, LOG, DEVICE, WORKSPACE, SCHEDULE, ATTACHMENT, APPROVAL, QUESTION, EVENT, NOTIF, USER,
];

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_kind_mints_its_own_shape() {
        for kind in ALL {
            let id = kind.mint();
            assert!(kind.matches(&id), "{id} must match {kind:?}");
            assert!(
                ALL.iter()
                    .filter(|other| **other != kind)
                    .all(|other| !other.matches(&id)),
                "{id} must not match another kind"
            );
        }
    }

    #[test]
    fn a_session_id_is_a_prefix_plus_nine_crockford_characters() {
        let id = SESSION.mint();
        assert!(id.starts_with("ses-"), "{id}");
        assert_eq!(id.len(), 13, "{id}");
        let rest = &id[4..];
        assert!(
            rest.bytes().all(
                |byte| CROCKFORD.contains(&byte) && byte.is_ascii_uppercase()
                    || byte.is_ascii_digit()
            ),
            "{id}"
        );
    }

    #[test]
    fn crockford_excludes_the_confusable_letters() {
        for banned in ['I', 'L', 'O', 'U'] {
            let value = format!("ses-{}", banned.to_string().repeat(9));
            assert!(!SESSION.matches(&value), "{value} must not be a session id");
        }
    }

    #[test]
    fn a_log_id_is_longer_and_mixes_case() {
        // The alphabet itself is the contract: a sample must be able to carry
        // lowercase, which the Crockford kinds never do.
        assert_eq!(LOG.len, 16);
        assert!(LOG.alphabet.contains(&b'a'));
        assert!(!SESSION.alphabet.contains(&b'a'));
    }

    #[test]
    fn shapes_that_are_not_ids_are_rejected() {
        for value in [
            "",
            "ses",
            "ses-",
            "ses-12345678",
            "ses-1234567890",
            "ses-12345678I",
            "SES-123456789",
            "ses_123456789",
            "22222222-2222-4222-8222-222222222222",
        ] {
            assert!(!SESSION.matches(value), "{value} must be rejected");
        }
    }

    #[test]
    fn prefixes_are_unique() {
        for (index, kind) in ALL.iter().enumerate() {
            for other in ALL.iter().skip(index + 1) {
                assert_ne!(kind.prefix, other.prefix);
            }
        }
    }

    #[test]
    fn minted_ids_do_not_repeat() {
        let mut seen = std::collections::HashSet::new();
        for _ in 0..1000 {
            assert!(seen.insert(SESSION.mint()));
        }
    }
}
