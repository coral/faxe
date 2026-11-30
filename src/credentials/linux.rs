use secret_service::{EncryptionType, Error, blocking::SecretService};

pub(super) fn save_password(entry: &keyring::Entry, password: &str) -> keyring::Result<()> {
    match entry.set_password(password) {
        Err(keyring::Error::NoStorageAccess(error)) => {
            // The keyring store assumes the default collection already exists.
            // Fresh desktops can expose Secret Service before a wallet is set up.
            // Ask the service directly instead of inspecting the store's error:
            // its type belongs to whichever secret-service version keyring uses.
            match ensure_default_collection() {
                Ok(true) => entry.set_password(password),
                Ok(false) => Err(keyring::Error::NoStorageAccess(error)),
                Err(error) => Err(keyring::Error::NoStorageAccess(Box::new(error))),
            }
        }
        result => result,
    }
}

/// Returns whether the default collection had to be created.
fn ensure_default_collection() -> Result<bool, Error> {
    let service = SecretService::connect(EncryptionType::Dh)?;
    match service.get_default_collection() {
        Ok(_) => Ok(false),
        Err(Error::NoResult) => {
            // Passing the alias makes creation race-safe and lets the desktop
            // show its native setup prompt. Never use the ephemeral session store.
            service.create_collection("Default", "default")?;
            Ok(true)
        }
        Err(error) => Err(error),
    }
}
