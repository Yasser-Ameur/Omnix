//! Keys live in the OS credential store under the `keyring` service `omnix`,
//! user `<provider>_api_key`, never in `config.toml`. `OMNIX_<PROVIDER>_API_KEY`
//! (the provider's name upper cased, as `OMNIX_ANTHROPIC_API_KEY` or
//! `OMNIX_OPENAI_API_KEY`) overrides the stored value when set, for any
//! provider, so a shell that already exports a key never has to run `setup`
//! first.

use anyhow::Result;

const SERVICE: &str = "omnix";

fn env_var_name(provider: &str) -> String {
    format!("OMNIX_{}_API_KEY", provider.to_uppercase())
}

/// The environment variable first, then the credential store; `None` when
/// neither has an entry.
pub fn resolve(provider: &str) -> Result<Option<String>> {
    if let Ok(v) = std::env::var(env_var_name(provider))
        && !v.is_empty()
    {
        return Ok(Some(v));
    }
    let entry = keyring::Entry::new(SERVICE, &format!("{provider}_api_key"))?;
    match entry.get_password() {
        Ok(v) => Ok(Some(v)),
        Err(keyring::Error::NoEntry) => Ok(None),
        Err(e) => Err(anyhow::anyhow!(
            "credential store read for `{provider}`: {e}"
        )),
    }
}

pub fn store(provider: &str, value: &str) -> Result<()> {
    let entry = keyring::Entry::new(SERVICE, &format!("{provider}_api_key"))?;
    entry.set_password(value)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    // The credential store itself needs a real OS backend (Windows
    // Credential Manager, the macOS keychain, the Linux secret service),
    // which is not cheap to fake in a unit test; the env override is, and it
    // is the branch worth proving takes priority.
    #[test]
    fn an_env_var_wins_over_whatever_the_credential_store_holds() {
        let name = env_var_name("anthropic_test_only");
        // SAFETY: this test owns the variable name end to end and clears it
        // before returning, single-threaded within this process's test.
        unsafe {
            std::env::set_var(&name, "from-env");
        }
        let got = resolve("anthropic_test_only").unwrap();
        unsafe {
            std::env::remove_var(&name);
        }
        assert_eq!(got.as_deref(), Some("from-env"));
    }

    #[test]
    fn an_empty_env_var_falls_through_instead_of_resolving_to_blank() {
        let name = env_var_name("openai_test_only_empty");
        unsafe {
            std::env::set_var(&name, "");
        }
        let got = resolve("openai_test_only_empty");
        unsafe {
            std::env::remove_var(&name);
        }
        // With no credential store entry for this made-up provider name
        // either, an empty env var must not be mistaken for a real key.
        assert!(got.is_err() || got.unwrap().is_none());
    }
}
