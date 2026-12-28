//! The password of an account (RFC 0005 section 1): what it may be, and the argon2id hash that is all the engine keeps of it.

use std::fmt;

use argon2::password_hash::phc::PasswordHash;
use argon2::{Algorithm, Argon2, Params, PasswordHasher, PasswordVerifier, Version};
use rand::RngCore;

use super::name;

pub const MIN_LEN: usize = 10;
pub const MAX_LEN: usize = 256;

/// May an account have this password from now on? `Err` says why not. It holds when a password is set: one that was a token before
/// may be shorter and goes on working.
pub fn check(password: &str, name: &str) -> Result<(), String> {
    if !(MIN_LEN..=MAX_LEN).contains(&password.chars().count()) {
        return Err(format!("a password has {MIN_LEN} to {MAX_LEN} characters"));
    }
    if password.chars().any(char::is_control) {
        return Err("a password has no control characters, such as a tab or a line break".into());
    }
    if name::is_same(password, name) {
        return Err("the password must not be the user name".into());
    }
    Ok(())
}

/// What one hash costs. It is written into the hash, so a password goes on being checked with the cost it was hashed with.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Cost {
    memory_kib: u32,
    passes: u32,
    lanes: u32,
}

impl Cost {
    /// What the RFC asks for: 19 MiB, 2 passes, 1 lane.
    pub const STANDARD: Self = Self { memory_kib: 19 * 1024, passes: 2, lanes: 1 };
    /// The least there is, for tests that hash many passwords. It protects nothing.
    pub const FOR_TESTS: Self = Self { memory_kib: 8, passes: 1, lanes: 1 };
    /// More than anybody would choose. A file that asks for it is wrong, and would take the memory of the PLC's readers.
    const MOST: Self = Self { memory_kib: 1024 * 1024, passes: 64, lanes: 64 };

    fn params(self) -> Params {
        Params::new(self.memory_kib, self.passes, self.lanes, None).expect("the costs above are ones argon2 takes")
    }

    fn is_sane(params: &Params) -> bool {
        params.m_cost() <= Self::MOST.memory_kib
            && params.t_cost() <= Self::MOST.passes
            && params.p_cost() <= Self::MOST.lanes
    }
}

/// The hash of a password with its salt and its cost, in the PHC text format. It is never shown: `Debug` hides it.
#[derive(Clone, PartialEq, Eq)]
pub struct Hash(String);

impl Hash {
    /// Takes the memory and the time of `cost`, so it has no place on a thread that also polls.
    pub fn of(password: &str, cost: Cost) -> Self {
        let mut salt = [0; 16];
        rand::rng().fill_bytes(&mut salt);
        let argon2 = Argon2::new(Algorithm::Argon2id, Version::V0x13, cost.params());
        let hash = argon2.hash_password_with_salt(password.as_bytes(), &salt);
        Self(hash.expect("a salt of 16 bytes and a password that fits into memory").to_string())
    }

    /// Is it this password? Takes as long as [`Hash::of`] did, right or wrong.
    pub fn is_of(&self, password: &str) -> bool {
        let Ok(hash) = PasswordHash::new(&self.0) else { return false };
        // the algorithm and the cost are those of the hash, whatever this Argon2 has
        Argon2::default().verify_password(password.as_bytes(), &hash).is_ok()
    }

    /// A hash that no password has. Checking it takes as long as checking one of an account does.
    pub(super) fn of_nobody(cost: Cost) -> Self {
        use argon2::password_hash::phc::{Output, ParamsString, Salt};
        let mut random = [0; 48];
        rand::rng().fill_bytes(&mut random);
        let nobody = PasswordHash {
            algorithm: Algorithm::Argon2id.ident(),
            version: Some(Version::V0x13.into()),
            params: ParamsString::try_from(&cost.params()).expect("the costs above can be written"),
            salt: Some(Salt::new(&random[..16]).expect("16 bytes are a salt")),
            hash: Some(Output::new(&random[16..]).expect("32 bytes are a hash")),
        };
        Self(nobody.to_string())
    }

    /// The hash in this text, `None` when it is none that can be checked.
    pub(super) fn from_text(text: &str) -> Option<Self> {
        let hash = PasswordHash::new(text).ok()?;
        let known = Algorithm::try_from(hash.algorithm.as_str()).ok()? == Algorithm::Argon2id
            && hash.version.is_none_or(|version| Version::try_from(version).is_ok())
            && hash.salt.is_some()
            && hash.hash.is_some()
            && Params::try_from(&hash).is_ok_and(|params| Cost::is_sane(&params));
        known.then(|| Self(text.to_string()))
    }

    /// For the file of the accounts, and for nothing else.
    pub(super) fn as_text(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for Hash {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Hash(…)")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};

    #[test]
    fn a_password_is_10_to_256_characters_without_control_characters_and_not_the_name() {
        for good in ["ten chars!", "żółć żółć ż", &"x".repeat(256), "  spaces count  "] {
            assert_eq!(check(good, "anna"), Ok(()), "{good}");
        }
        for (bad, name, why) in [
            ("", "anna", "10 to 256"),
            ("nine char", "anna", "10 to 256"),
            (&*"x".repeat(257), "anna", "10 to 256"),
            ("with\ta tab in it", "anna", "control"),
            ("with a line\n", "anna", "control"),
            ("with a nul \0", "anna", "control"),
            ("anna.example", "anna.example", "user name"),
            ("Anna.Example", "anna.example", "user name"),
        ] {
            let refused = check(bad, name).unwrap_err();
            assert!(refused.contains(why), "{bad:?}: {refused}");
        }
    }

    #[test]
    fn a_hash_is_argon2id_with_the_cost_of_the_rfc_and_a_salt_of_its_own() {
        let (one, other) = (Hash::of("the same one", Cost::STANDARD), Hash::of("the same one", Cost::STANDARD));
        assert!(one.as_text().starts_with("$argon2id$v=19$m=19456,t=2,p=1$"), "the cost is what is promised");
        assert_ne!(one, other);
        assert!(one.is_of("the same one") && other.is_of("the same one"));
        for wrong in ["the same on", "The same one", "the same one ", ""] {
            assert!(!one.is_of(wrong), "{wrong:?}");
        }
    }

    #[test]
    fn a_password_is_checked_with_the_cost_it_was_hashed_with() {
        // of another implementation (the test vectors of the argon2 reference code), with a cost nothing here has
        let foreign = "$argon2id$v=19$m=256,t=2,p=1$c29tZXNhbHQ$nf65EOgLrQMR/uIPnA4rEsF5h7TKyQwu9U1bMCHGi/4";
        let hash = Hash::from_text(foreign).unwrap();
        assert!(hash.is_of("password") && !hash.is_of("passwort"));
        assert!(Hash::of("cheap", Cost::FOR_TESTS).is_of("cheap"));
    }

    #[test]
    fn a_short_token_and_a_long_one_are_passwords_too() {
        for token in ["x", &"0123456789abcdef".repeat(1000)] {
            assert!(Hash::of(token, Cost::FOR_TESTS).is_of(token));
        }
    }

    #[test]
    fn a_text_that_is_no_hash_of_ours_is_refused() {
        let good = Hash::of("whatever it is", Cost::FOR_TESTS);
        assert_eq!(Hash::from_text(good.as_text()), Some(good.clone()));
        let text = good.as_text();
        for bad in [
            "",
            "whatever it is",
            "$argon2id$v=19$m=8,t=1,p=1",
            "$argon2id$v=19$m=8,t=1,p=1$c29tZXNhbHQ",
            "$2b$12$abcdefghijklmnopqrstuuJ8Fd0fQ0pXU1sX7kbn3VZXyv3n0G0Ei",
            &text.replace("argon2id", "argon2i"),
            &text.replace("v=19", "v=77"),
            &text.replace("m=8,", "m=1,"),
            &text.replace("m=8,", "m=4000000000,"),
            &text.replace("t=1,", "t=4000000000,"),
        ] {
            assert!(Hash::from_text(bad).is_none(), "{bad}");
        }
    }

    #[test]
    fn nobody_sees_a_hash_in_a_log() {
        assert_eq!(format!("{:?}", Hash::of("whatever it is", Cost::FOR_TESTS)), "Hash(…)");
    }

    /// The time says nothing about whether there is such an account. The fastest of each, measured in turns until it
    /// shows, because the machine may be busy; without a hash it would be a thousandth, however often it is measured.
    #[test]
    fn a_name_that_nobody_has_takes_as_long_to_check() {
        let once = |hash: &Hash| {
            let begun = Instant::now();
            assert!(!hash.is_of("a wrong password"));
            begun.elapsed()
        };
        let (somebody, nobody) = (Hash::of("the right one", Cost::STANDARD), Hash::of_nobody(Cost::STANDARD));
        assert_eq!(Hash::from_text(nobody.as_text()), Some(nobody.clone()));
        let (mut of_nobody, mut of_somebody) = (Duration::MAX, Duration::MAX);
        let alike = (0..30).any(|_| {
            of_nobody = of_nobody.min(once(&nobody));
            of_somebody = of_somebody.min(once(&somebody));
            4 * of_nobody > of_somebody
        });
        assert!(alike, "{of_nobody:?} and {of_somebody:?}");
    }
}
