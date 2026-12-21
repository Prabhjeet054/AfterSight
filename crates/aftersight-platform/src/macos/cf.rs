//! Typed reads from Core Foundation dictionaries.

use std::ptr::NonNull;

use objc2_core_foundation::{
    CFBoolean, CFDictionary, CFGetTypeID, CFNumber, CFNumberType, CFString, CFType, ConcreteType,
};

pub(super) fn dict_value<'a>(dict: &'a CFDictionary, key: &CFString) -> Option<&'a CFType> {
    // SAFETY: `key` is a live `CFString`. The returned pointer is borrowed
    // from `dict`, which outlives the returned reference.
    let raw = unsafe { dict.value(std::ptr::from_ref(key).cast()) };
    let ptr = NonNull::new(raw.cast_mut())?;
    // SAFETY: `ptr` is a non-null CF object borrowed from `dict`.
    Some(unsafe { ptr.cast::<CFType>().as_ref() })
}

pub(super) fn dict_i32(dict: &CFDictionary, key: &CFString) -> Option<i32> {
    let value = dict_value(dict, key)?;
    if CFGetTypeID(Some(value)) != CFNumber::type_id() {
        return None;
    }
    // SAFETY: the type id check above proved this object is a `CFNumber`.
    let number = unsafe { &*std::ptr::from_ref(value).cast::<CFNumber>() };
    let mut out = 0_i32;
    // SAFETY: `out` is a writable `i32`. `SInt32Type` matches that layout.
    // The call only writes `out` when it returns true.
    let ok = unsafe { number.value(CFNumberType::SInt32Type, std::ptr::from_mut(&mut out).cast()) };
    ok.then_some(out)
}

pub(super) fn dict_string(dict: &CFDictionary, key: &CFString) -> Option<String> {
    let value = dict_value(dict, key)?;
    if CFGetTypeID(Some(value)) != CFString::type_id() {
        return None;
    }
    // SAFETY: the type id check above proved this object is a `CFString`.
    let text = unsafe { &*std::ptr::from_ref(value).cast::<CFString>() };
    Some(text.to_string())
}

pub(super) fn dict_bool(dict: &CFDictionary, key: &CFString) -> Option<bool> {
    let value = dict_value(dict, key)?;
    if CFGetTypeID(Some(value)) != CFBoolean::type_id() {
        return None;
    }
    // SAFETY: the type id check above proved this object is a `CFBoolean`.
    let flag = unsafe { &*std::ptr::from_ref(value).cast::<CFBoolean>() };
    Some(flag.as_bool())
}

#[cfg(test)]
mod tests {
    use objc2_core_foundation::{CFDictionary, CFRetained};

    use super::*;

    #[test]
    fn typed_reads_check_the_type_first() {
        let number_key = CFString::from_static_str("n");
        let text_key = CFString::from_static_str("s");
        let flag_key = CFString::from_static_str("b");
        let number = CFNumber::new_i32(42);
        let text = CFString::from_static_str("hello");
        let flag = CFBoolean::new(true);
        let dict: CFRetained<CFDictionary<CFString, CFType>> = CFDictionary::from_slices(
            &[&*number_key, &*text_key, &*flag_key],
            &[number.as_ref(), text.as_ref(), flag.as_ref()],
        );
        let dict: &CFDictionary = dict.as_opaque();
        assert_eq!(dict_i32(dict, &number_key), Some(42));
        assert_eq!(dict_string(dict, &text_key).as_deref(), Some("hello"));
        assert_eq!(dict_bool(dict, &flag_key), Some(true));
        assert_eq!(dict_i32(dict, &text_key), None, "a string is not a number");
        assert_eq!(dict_string(dict, &flag_key), None, "a boolean is not a string");
        assert_eq!(dict_bool(dict, &number_key), None, "a number is not a boolean");
        assert_eq!(dict_i32(dict, &CFString::from_static_str("absent")), None);
    }
}
