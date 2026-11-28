//! macOS login-keychain master key.
//!
//! Service `com.aftersight.master`. The item is stored in the file-based login
//! keychain with `kSecAttrAccessibleWhenUnlockedThisDeviceOnly` and
//! `kSecAttrSynchronizable` false. It is unavailable while the device is locked
//! and it is not copied to iCloud Keychain. The data-protection keychain is not
//! used: that store rejects an unsigned process with `errSecMissingEntitlement`.

use core_foundation::base::{CFGetTypeID, CFRelease, CFType, CFTypeRef, TCFType};
use core_foundation::boolean::CFBoolean;
use core_foundation::data::CFData;
use core_foundation::dictionary::CFDictionary;
use core_foundation::string::{CFString, CFStringRef};
use security_framework_sys::access_control::kSecAttrAccessibleWhenUnlockedThisDeviceOnly;
use security_framework_sys::base::{errSecDuplicateItem, errSecItemNotFound};
use security_framework_sys::item::{
    kSecAttrAccount, kSecAttrService, kSecAttrSynchronizable, kSecClass, kSecClassGenericPassword,
    kSecReturnData, kSecValueData,
};
use security_framework_sys::keychain_item::{
    SecItemAdd, SecItemCopyMatching, SecItemDelete, SecItemUpdate,
};
use zeroize::Zeroize;

use aftersight_core::CoreError;

use crate::secret::MasterKey;
use crate::store::{KeyRotation, KeyStore};
use crate::MASTER_KEY_SERVICE;

const ACCOUNT_CURRENT: &str = "current";
const ACCOUNT_PENDING: &str = "pending";

extern "C" {
    static kSecAttrAccessible: CFStringRef;
}

/// Login-keychain store for the master key.
#[derive(Clone, Copy)]
pub struct MacKeychainStore;

impl MacKeychainStore {
    /// The production store. The service name is [`MASTER_KEY_SERVICE`].
    pub fn new() -> Self {
        Self
    }
}

impl Default for MacKeychainStore {
    fn default() -> Self {
        Self::new()
    }
}

impl KeyStore for MacKeychainStore {
    fn load_or_create_master(&self) -> Result<MasterKey, CoreError> {
        if read_account(ACCOUNT_PENDING)?.is_some() {
            return Err(CoreError::crypto("key rotation is incomplete"));
        }
        if let Some(current) = read_account(ACCOUNT_CURRENT)? {
            return Ok(current);
        }
        let created = MasterKey::generate()?;
        write_account(ACCOUNT_CURRENT, &created)?;
        Ok(created)
    }

    fn rotate_master(&self) -> Result<KeyRotation, CoreError> {
        if read_account(ACCOUNT_PENDING)?.is_some() {
            return Err(CoreError::crypto("key rotation is already pending"));
        }
        let Some(previous) = read_account(ACCOUNT_CURRENT)? else {
            return Err(CoreError::crypto("master key is missing"));
        };
        let next = MasterKey::generate()?;
        write_account(ACCOUNT_PENDING, &next)?;
        Ok(KeyRotation::new(previous, next))
    }

    fn commit_rotation(&self) -> Result<(), CoreError> {
        let Some(pending) = read_account(ACCOUNT_PENDING)? else {
            return Err(CoreError::crypto("no key rotation is pending"));
        };
        write_account(ACCOUNT_CURRENT, &pending)?;
        delete_account(ACCOUNT_PENDING)
    }

    fn abort_rotation(&self) -> Result<(), CoreError> {
        if read_account(ACCOUNT_PENDING)?.is_none() {
            return Err(CoreError::crypto("no key rotation is pending"));
        }
        delete_account(ACCOUNT_PENDING)
    }

    fn destroy_master(&self) -> Result<(), CoreError> {
        delete_account(ACCOUNT_CURRENT)?;
        delete_account(ACCOUNT_PENDING)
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
        })
    }
}

fn base_pairs(account: &str) -> Vec<(CFString, CFType)> {
    vec![
        (sec(Attr::Class), sec(Attr::GenericPassword).into_CFType()),
        (sec(Attr::Service), CFString::from(MASTER_KEY_SERVICE).into_CFType()),
        (sec(Attr::Account), CFString::from(account).into_CFType()),
        (sec(Attr::Accessible), sec(Attr::ThisDeviceOnly).into_CFType()),
        (sec(Attr::Synchronizable), CFBoolean::from(false).into_CFType()),
    ]
}

fn write_account(account: &str, key: &MasterKey) -> Result<(), CoreError> {
    key.with_key(|bytes| store_secret(account, bytes))
}

fn store_secret(account: &str, secret: &[u8]) -> Result<(), CoreError> {
    let mut pairs = base_pairs(account);
    pairs.push((sec(Attr::ValueData), CFData::from_buffer(secret).into_CFType()));
    let created = CFDictionary::from_CFType_pairs(&pairs);
    // SAFETY: `created` is a live attribute dictionary. A null result pointer
    // tells SecItemAdd not to return the new item.
    let status = unsafe { SecItemAdd(created.as_concrete_TypeRef(), std::ptr::null_mut()) };
    if status == errSecDuplicateItem {
        let query = CFDictionary::from_CFType_pairs(&base_pairs(account));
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

fn read_account(account: &str) -> Result<Option<MasterKey>, CoreError> {
    let mut pairs = base_pairs(account);
    pairs.push((sec(Attr::ReturnData), CFBoolean::from(true).into_CFType()));
    let query = CFDictionary::from_CFType_pairs(&pairs);
    let mut result: CFTypeRef = std::ptr::null();
    // SAFETY: `query` is a live search dictionary. On success, SecItemCopyMatching
    // writes a +1 object that `copy_password` releases.
    let status = unsafe { SecItemCopyMatching(query.as_concrete_TypeRef(), &mut result) };
    if status == errSecItemNotFound {
        return Ok(None);
    }
    status_ok(status, "keychain item could not be read")?;
    let mut bytes = copy_password(result)?;
    let parsed = master_from_stored(&bytes);
    bytes.zeroize();
    parsed.map(Some)
}

fn delete_account(account: &str) -> Result<(), CoreError> {
    let query = CFDictionary::from_CFType_pairs(&base_pairs(account));
    // SAFETY: `query` is a live search dictionary. SecItemDelete removes matching
    // login-keychain items and does not follow other stores.
    let status = unsafe { SecItemDelete(query.as_concrete_TypeRef()) };
    if status == errSecItemNotFound {
        return Ok(());
    }
    status_ok(status, "keychain item could not be deleted")
}

fn copy_password(result: CFTypeRef) -> Result<Vec<u8>, CoreError> {
    if result.is_null() {
        return Err(CoreError::crypto("keychain item could not be read"));
    }
    // SAFETY: `result` is the +1 object from SecItemCopyMatching. CFGetTypeID
    // does not consume it. A data object is adopted with wrap_under_create_rule.
    // Any other type is released here.
    unsafe {
        if CFGetTypeID(result) != CFData::type_id() {
            CFRelease(result);
            return Err(CoreError::crypto("keychain item could not be read"));
        }
        let data = CFData::wrap_under_create_rule(result.cast());
        Ok(data.bytes().to_vec())
    }
}

fn master_from_stored(bytes: &[u8]) -> Result<MasterKey, CoreError> {
    let Ok(array) = <[u8; 32]>::try_from(bytes) else {
        return Err(CoreError::crypto("stored master key is unusable"));
    };
    Ok(MasterKey::from_bytes(array))
}

fn status_ok(status: i32, message: &'static str) -> Result<(), CoreError> {
    if status == 0 {
        Ok(())
    } else {
        Err(CoreError::crypto(message))
    }
}
