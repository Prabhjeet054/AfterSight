//! macOS login-keychain master key (moved from `aftersight-crypto` in P2-04).
//!
//! Service `com.aftersight.master`. The item is stored in the file-based login
//! keychain with `kSecAttrAccessibleWhenUnlockedThisDeviceOnly` and
//! `kSecAttrSynchronizable` false. It is unavailable while the device is locked
//! and it is not copied to iCloud Keychain. The data-protection keychain is not
//! used: that store rejects an unsigned process with `errSecMissingEntitlement`.
//!
//! Two accounts: `current`, and `pending` during a rotation. Every call runs
//! on its own thread and is abandoned at the caller's deadline.

use std::time::Instant;

use core_foundation::base::{CFGetTypeID, CFRelease, CFType, CFTypeRef, TCFType};
use core_foundation::boolean::CFBoolean;
use core_foundation::data::CFData;
use core_foundation::dictionary::CFDictionary;
use core_foundation::string::{CFString, CFStringRef};
use secrecy::{ExposeSecret, SecretBox};
use security_framework_sys::access_control::kSecAttrAccessibleWhenUnlockedThisDeviceOnly;
use security_framework_sys::base::{errSecDuplicateItem, errSecItemNotFound};
use security_framework_sys::item::{
    kSecAttrAccount, kSecAttrService, kSecAttrSynchronizable, kSecClass, kSecClassGenericPassword,
    kSecReturnData, kSecUseAuthenticationUI, kSecValueData,
};
use security_framework_sys::keychain_item::{
    SecItemAdd, SecItemCopyMatching, SecItemDelete, SecItemUpdate,
};
use zeroize::Zeroize;

use crate::keystore::{
    generate_master, keystore_call, Availability, KeyStore, KeyStoreError, KeyStoreKind,
    MasterSecret, RotationKeys,
};

/// The production service name.
pub const MASTER_KEY_SERVICE: &str = "com.aftersight.master";

const ACCOUNT_CURRENT: &str = "current";
const ACCOUNT_PENDING: &str = "pending";

/// `errSecInteractionNotAllowed`: the keychain is locked and may not prompt.
const ERR_SEC_INTERACTION_NOT_ALLOWED: i32 = -25_308;
/// `errSecAuthFailed`: the user or the system refused access.
const ERR_SEC_AUTH_FAILED: i32 = -25_293;
/// `userCanceledErr`: the user dismissed the access prompt.
const ERR_USER_CANCELED: i32 = -128;

extern "C" {
    static kSecAttrAccessible: CFStringRef;
    static kSecUseAuthenticationUIFail: CFStringRef;
}

/// Login-keychain store for the master key.
#[derive(Clone, Debug)]
pub struct MacKeychain {
    service: String,
}

impl MacKeychain {
    /// The production store, service [`MASTER_KEY_SERVICE`].
    #[must_use]
    pub fn new() -> Self {
        Self { service: MASTER_KEY_SERVICE.to_owned() }
    }

    /// A store under another service name, for the conformance suite: it must
    /// never touch the real master key.
    #[must_use]
    pub fn with_service(service: &str) -> Self {
        Self { service: service.to_owned() }
    }

    fn call<T: Send + 'static>(
        &self,
        deadline: Instant,
        call: impl FnOnce(&str) -> Result<T, KeyStoreError> + Send + 'static,
    ) -> Result<T, KeyStoreError> {
        let service = self.service.clone();
        keystore_call(deadline, move || call(&service))
    }
}

impl Default for MacKeychain {
    fn default() -> Self {
        Self::new()
    }
}

impl KeyStore for MacKeychain {
    fn kind(&self) -> KeyStoreKind {
        KeyStoreKind::Keychain
    }

    fn is_available(&self) -> Availability {
        match probe_account(&self.service, ACCOUNT_CURRENT) {
            0 => Availability::Ready,
            status if status == errSecItemNotFound => Availability::Missing,
            // Locked, refused, or an error we do not know: all mean "do not
            // create a key", which is what Locked tells the caller.
            _ => Availability::Locked,
        }
    }

    fn load_master(&self, deadline: Instant) -> Result<MasterSecret, KeyStoreError> {
        self.call(deadline, |service| {
            if read_account(service, ACCOUNT_PENDING)?.is_some() {
                return Err(KeyStoreError::RotationPending);
            }
            read_account(service, ACCOUNT_CURRENT)?.ok_or(KeyStoreError::Missing)
        })
    }

    fn load_or_create_master(&self, deadline: Instant) -> Result<MasterSecret, KeyStoreError> {
        self.call(deadline, |service| {
            if read_account(service, ACCOUNT_PENDING)?.is_some() {
                return Err(KeyStoreError::RotationPending);
            }
            if let Some(current) = read_account(service, ACCOUNT_CURRENT)? {
                return Ok(current);
            }
            let created = generate_master()?;
            store_secret(service, ACCOUNT_CURRENT, created.expose_secret())?;
            Ok(created)
        })
    }

    fn delete_master(&self) -> Result<(), KeyStoreError> {
        delete_account(&self.service, ACCOUNT_CURRENT)?;
        delete_account(&self.service, ACCOUNT_PENDING)
    }

    fn begin_rotation(&self, deadline: Instant) -> Result<RotationKeys, KeyStoreError> {
        self.call(deadline, |service| {
            if read_account(service, ACCOUNT_PENDING)?.is_some() {
                return Err(KeyStoreError::RotationPending);
            }
            let Some(previous) = read_account(service, ACCOUNT_CURRENT)? else {
                return Err(KeyStoreError::Missing);
            };
            let next = generate_master()?;
            store_secret(service, ACCOUNT_PENDING, next.expose_secret())?;
            Ok(RotationKeys { previous, next })
        })
    }

    fn commit_rotation(&self, deadline: Instant) -> Result<(), KeyStoreError> {
        self.call(deadline, |service| {
            let Some(pending) = read_account(service, ACCOUNT_PENDING)? else {
                return Err(KeyStoreError::NoRotation);
            };
            store_secret(service, ACCOUNT_CURRENT, pending.expose_secret())?;
            delete_account(service, ACCOUNT_PENDING)
        })
    }

    fn abort_rotation(&self, deadline: Instant) -> Result<(), KeyStoreError> {
        self.call(deadline, |service| {
            if read_account(service, ACCOUNT_PENDING)?.is_none() {
                return Err(KeyStoreError::NoRotation);
            }
            delete_account(service, ACCOUNT_PENDING)
        })
    }
}

enum Attr {
    Class,
    GenericPassword,
    Service,
    Account,
    Accessible,
    ThisDeviceOnly,
    Synchronizable,
    ValueData,
    ReturnData,
    AuthenticationUi,
    AuthenticationUiFail,
}

fn sec(attr: Attr) -> CFString {
    // SAFETY: each symbol is a Security.framework `CFString` constant with
    // process lifetime. `wrap_under_get_rule` retains it for this wrapper and
    // does not release the constant.
    unsafe {
        CFString::wrap_under_get_rule(match attr {
            Attr::Class => kSecClass,
            Attr::GenericPassword => kSecClassGenericPassword,
            Attr::Service => kSecAttrService,
            Attr::Account => kSecAttrAccount,
            Attr::Accessible => kSecAttrAccessible,
            Attr::ThisDeviceOnly => kSecAttrAccessibleWhenUnlockedThisDeviceOnly,
            Attr::Synchronizable => kSecAttrSynchronizable,
            Attr::ValueData => kSecValueData,
            Attr::ReturnData => kSecReturnData,
            Attr::AuthenticationUi => kSecUseAuthenticationUI,
            Attr::AuthenticationUiFail => kSecUseAuthenticationUIFail,
        })
    }
}

fn base_pairs(service: &str, account: &str) -> Vec<(CFString, CFType)> {
    vec![
        (sec(Attr::Class), sec(Attr::GenericPassword).into_CFType()),
        (sec(Attr::Service), CFString::from(service).into_CFType()),
        (sec(Attr::Account), CFString::from(account).into_CFType()),
        (sec(Attr::Accessible), sec(Attr::ThisDeviceOnly).into_CFType()),
        (sec(Attr::Synchronizable), CFBoolean::from(false).into_CFType()),
    ]
}

/// The status of an attribute-only lookup: no secret is read and no prompt
/// is allowed.
fn probe_account(service: &str, account: &str) -> i32 {
    let mut pairs = base_pairs(service, account);
    pairs.push((sec(Attr::AuthenticationUi), sec(Attr::AuthenticationUiFail).into_CFType()));
    let query = CFDictionary::from_CFType_pairs(&pairs);
    // SAFETY: `query` is a live search dictionary. A null result pointer asks
    // only for the status; nothing is returned or leaked.
    unsafe { SecItemCopyMatching(query.as_concrete_TypeRef(), std::ptr::null_mut()) }
}

fn store_secret(service: &str, account: &str, secret: &[u8]) -> Result<(), KeyStoreError> {
    let mut pairs = base_pairs(service, account);
    pairs.push((sec(Attr::ValueData), CFData::from_buffer(secret).into_CFType()));
    let created = CFDictionary::from_CFType_pairs(&pairs);
    // SAFETY: `created` is a live attribute dictionary. A null result pointer
    // tells SecItemAdd not to return the new item.
    let status = unsafe { SecItemAdd(created.as_concrete_TypeRef(), std::ptr::null_mut()) };
    if status == errSecDuplicateItem {
        let query = CFDictionary::from_CFType_pairs(&base_pairs(service, account));
        let update = CFDictionary::from_CFType_pairs(&[(
            sec(Attr::ValueData),
            CFData::from_buffer(secret).into_CFType(),
        )]);
        // SAFETY: both dictionaries are live. SecItemUpdate copies the secret
        // into the existing login-keychain item.
        let updated =
            unsafe { SecItemUpdate(query.as_concrete_TypeRef(), update.as_concrete_TypeRef()) };
        return status_ok(updated, "keychain item could not be stored");
    }
    status_ok(status, "keychain item could not be stored")
}

fn read_account(service: &str, account: &str) -> Result<Option<MasterSecret>, KeyStoreError> {
    let mut pairs = base_pairs(service, account);
    pairs.push((sec(Attr::ReturnData), CFBoolean::from(true).into_CFType()));
    let query = CFDictionary::from_CFType_pairs(&pairs);
    let mut result: CFTypeRef = std::ptr::null();
    // SAFETY: `query` is a live search dictionary. On success, SecItemCopyMatching
    // writes a +1 object that `copy_password` releases.
    let status = unsafe { SecItemCopyMatching(query.as_concrete_TypeRef(), &raw mut result) };
    if status == errSecItemNotFound {
        return Ok(None);
    }
    status_ok(status, "keychain item could not be read")?;
    let mut bytes = copy_password(result)?;
    let parsed = master_from_stored(&bytes);
    bytes.zeroize();
    parsed.map(Some)
}

fn delete_account(service: &str, account: &str) -> Result<(), KeyStoreError> {
    let query = CFDictionary::from_CFType_pairs(&base_pairs(service, account));
    // SAFETY: `query` is a live search dictionary. SecItemDelete removes matching
    // login-keychain items and does not follow other stores.
    let status = unsafe { SecItemDelete(query.as_concrete_TypeRef()) };
    if status == errSecItemNotFound {
        return Ok(());
    }
    status_ok(status, "keychain item could not be deleted")
}

fn copy_password(result: CFTypeRef) -> Result<Vec<u8>, KeyStoreError> {
    if result.is_null() {
        return Err(KeyStoreError::Backend("keychain item could not be read"));
    }
    // SAFETY: `result` is the +1 object from SecItemCopyMatching. CFGetTypeID
    // does not consume it. A data object is adopted with wrap_under_create_rule.
    // Any other type is released here.
    unsafe {
        if CFGetTypeID(result) != CFData::type_id() {
            CFRelease(result);
            return Err(KeyStoreError::Backend("keychain item could not be read"));
        }
        let data = CFData::wrap_under_create_rule(result.cast());
        Ok(data.bytes().to_vec())
    }
}

fn master_from_stored(bytes: &[u8]) -> Result<MasterSecret, KeyStoreError> {
    let Ok(array) = <[u8; 32]>::try_from(bytes) else {
        return Err(KeyStoreError::Corrupt);
    };
    Ok(SecretBox::new(Box::new(array)))
}

fn status_ok(status: i32, message: &'static str) -> Result<(), KeyStoreError> {
    match status {
        0 => Ok(()),
        ERR_SEC_INTERACTION_NOT_ALLOWED | ERR_SEC_AUTH_FAILED | ERR_USER_CANCELED => {
            Err(KeyStoreError::Locked)
        }
        _ => Err(KeyStoreError::Backend(message)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn statuses_map_to_locked_or_backend_and_never_to_missing() {
        assert_eq!(status_ok(0, "x"), Ok(()));
        for locked in [ERR_SEC_INTERACTION_NOT_ALLOWED, ERR_SEC_AUTH_FAILED, ERR_USER_CANCELED] {
            assert_eq!(status_ok(locked, "x"), Err(KeyStoreError::Locked));
        }
        assert_eq!(status_ok(-1, "x"), Err(KeyStoreError::Backend("x")));
        assert_eq!(master_from_stored(&[1; 31]).err(), Some(KeyStoreError::Corrupt));
        assert_eq!(master_from_stored(&[7; 32]).expect("32 bytes").expose_secret(), &[7; 32]);
    }

    #[test]
    fn an_unknown_service_is_missing_without_a_prompt() {
        let store = MacKeychain::with_service("com.aftersight.platform.unit.absent");
        assert_eq!(store.is_available(), Availability::Missing);
        let soon = Instant::now() + std::time::Duration::from_secs(30);
        assert_eq!(store.load_master(soon).err(), Some(KeyStoreError::Missing));
        assert_eq!(store.delete_master(), Ok(()), "deleting nothing is success");
    }

    #[test]
    #[ignore = "creates and deletes the login-keychain item com.aftersight.master"]
    fn keychain_item_is_created_loaded_and_not_synchronizable() {
        use std::process::Command;

        let find = || {
            Command::new("/usr/bin/security")
                .args(["find-generic-password", "-s", MASTER_KEY_SERVICE])
                .output()
                .expect("security")
        };
        assert!(!find().status.success(), "refusing to replace an existing master key item");
        let store = MacKeychain::new();
        let soon = Instant::now() + std::time::Duration::from_secs(60);
        let created = store.load_or_create_master(soon).expect("create");
        let cleanup = Cleanup(store.clone());
        let loaded = store.load_master(soon).expect("load");
        assert_eq!(created.expose_secret(), loaded.expose_secret());
        assert_eq!(store.is_available(), Availability::Ready);

        let found = find();
        assert!(found.status.success());
        let listing = format!(
            "{}{}",
            String::from_utf8_lossy(&found.stdout),
            String::from_utf8_lossy(&found.stderr)
        );
        assert!(listing.contains(MASTER_KEY_SERVICE));
        // The login keychain is the file keychain. iCloud Keychain items live in a
        // different store, and `find-generic-password` does not print a sync flag
        // for a file-keychain item. The item is written with synchronizable false
        // and WhenUnlockedThisDeviceOnly.
        assert!(listing.contains("login.keychain"), "keychain listing was {listing}");
        assert!(!listing.to_ascii_lowercase().contains("icloud"), "keychain listing was {listing}");
        drop(cleanup);
        assert!(!find().status.success());
    }

    struct Cleanup(MacKeychain);

    impl Drop for Cleanup {
        fn drop(&mut self) {
            let _ = self.0.delete_master();
        }
    }
}
