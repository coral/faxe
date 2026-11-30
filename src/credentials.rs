use faxe_engine::{Credentials, Error, Password, Result, Uuid};

#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "windows")]
mod windows_vault;

pub struct Keychain;

impl Credentials for Keychain {
    fn save_password(&self, profile: Uuid, password: &Password) -> Result<()> {
        save(profile, password.expose())
    }
    fn password(&self, profile: Uuid) -> Result<Option<Password>> {
        #[cfg(target_os = "windows")]
        if windows_vault::packaged()? {
            return windows_vault::load(profile);
        }
        match entry(profile)?.get_password() {
            Ok(value) => Ok(Some(Password::new(value))),
            Err(keyring::Error::NoEntry) => Ok(None),
            Err(error) => Err(Error::Credentials(error.to_string())),
        }
    }
    fn delete_password(&self, profile: Uuid) -> Result<()> {
        #[cfg(target_os = "windows")]
        if windows_vault::packaged()? {
            return windows_vault::delete(profile);
        }
        match entry(profile)?.delete_credential() {
            // A profile saved without a password has nothing to delete.
            Ok(()) | Err(keyring::Error::NoEntry) => Ok(()),
            Err(error) => Err(Error::Credentials(error.to_string())),
        }
    }
}

pub fn save(profile: Uuid, password: &str) -> Result<()> {
    #[cfg(target_os = "windows")]
    if windows_vault::packaged()? {
        return windows_vault::save(profile, password);
    }
    let entry = entry(profile)?;
    #[cfg(target_os = "linux")]
    let result = linux::save_password(&entry, password);
    #[cfg(not(target_os = "linux"))]
    let result = entry.set_password(password);
    result.map_err(|error| Error::Credentials(error.to_string()))
}

fn entry(profile: Uuid) -> Result<keyring::Entry> {
    keyring::Entry::new("com.coral.faxe.sip", &profile.to_string())
        .map_err(|error| Error::Credentials(error.to_string()))
}

#[derive(Clone)]
pub struct SecretEdit(pub String);

impl std::fmt::Debug for SecretEdit {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("[redacted]")
    }
}
