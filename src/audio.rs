//! Which apps use the microphone or play sound right now, as Core Audio lists them. That says nothing about what is
//! heard, and macOS asks no permission for it.
#![allow(unsafe_code)] // Core Audio is a C interface.

use std::ffi::c_void;
use std::ptr::{null, null_mut};

use objc2::rc::Retained;
use objc2_foundation::NSString;

#[derive(Clone, Debug, PartialEq)]
#[cfg_attr(debug_assertions, derive(serde::Deserialize))]
pub struct Process {
    /// Bundle identifier, often that of a helper: "net.imput.helium.helper". Empty for a program without one.
    pub app: String,
    pub input: bool,
    pub output: bool,
}

#[repr(C)]
struct Address {
    selector: u32,
    scope: u32,
    element: u32,
}

#[link(name = "CoreAudio", kind = "framework")]
unsafe extern "C" {
    fn AudioObjectGetPropertyDataSize(
        object: u32,
        address: *const Address,
        qualifier_size: u32,
        qualifier: *const c_void,
        size: *mut u32,
    ) -> i32;
    fn AudioObjectGetPropertyData(
        object: u32,
        address: *const Address,
        qualifier_size: u32,
        qualifier: *const c_void,
        size: *mut u32,
        data: *mut c_void,
    ) -> i32;
}

const SYSTEM: u32 = 1;

fn address(selector: &[u8; 4]) -> Address {
    Address { selector: u32::from_be_bytes(*selector), scope: u32::from_be_bytes(*b"glob"), element: 0 }
}

fn number(object: u32, selector: &[u8; 4]) -> Option<u32> {
    let (mut value, mut size) = (0u32, 4u32);
    // SAFETY: `value` has room for the four bytes `size` allows.
    let status = unsafe {
        AudioObjectGetPropertyData(object, &address(selector), 0, null(), &mut size, (&raw mut value).cast())
    };
    (status == 0 && size == 4).then_some(value)
}

fn name(object: u32) -> Option<String> {
    let (mut value, mut size) = (null_mut::<NSString>(), size_of::<*mut NSString>() as u32);
    // SAFETY: `value` has room for the one pointer `size` allows. It is a CFString, which is an NSString, and as with
    // every property that is an object, it is up to the caller to release it.
    unsafe {
        let status =
            AudioObjectGetPropertyData(object, &address(b"pbid"), 0, null(), &mut size, (&raw mut value).cast());
        if status == 0 { Retained::from_raw(value).map(|name| name.to_string()) } else { None }
    }
}

/// `None` if Core Audio does not say. Blocks, if only for a moment.
pub fn processes() -> Option<Vec<Process>> {
    // For trying things out: a file with a JSON list, never the real apps.
    #[cfg(debug_assertions)]
    if cfg!(test) || std::env::var_os("MEETY_HEX_DIR").is_some() {
        let file = std::env::var_os("MEETY_TEST_AUDIO").filter(|_| !cfg!(test))?;
        return serde_json::from_slice(&std::fs::read(file).ok()?).ok();
    }
    read()
}

fn read() -> Option<Vec<Process>> {
    let list = address(b"prs#");
    let mut size = 0u32;
    // SAFETY: only writes the size.
    if unsafe { AudioObjectGetPropertyDataSize(SYSTEM, &list, 0, null(), &mut size) } != 0 {
        return None;
    }
    let mut objects = vec![0u32; size as usize / 4];
    size = objects.len() as u32 * 4;
    // SAFETY: `objects` has room for `size` bytes.
    if unsafe { AudioObjectGetPropertyData(SYSTEM, &list, 0, null(), &mut size, objects.as_mut_ptr().cast()) } != 0 {
        return None;
    }
    objects.truncate(size as usize / 4);
    // A process that has just ended has no properties anymore.
    let process = |object: &u32| {
        let (input, output) = (number(*object, b"piri")? != 0, number(*object, b"piro")? != 0);
        Some(Process { app: name(*object).unwrap_or_default(), input, output })
    };
    Some(objects.iter().filter_map(process).collect())
}

/// Shows what is there: `cargo test live_audio -- --ignored --nocapture`.
#[test]
#[ignore]
fn live_audio() {
    let all = read().expect("Core Audio answers");
    assert!(!all.is_empty());
    for p in all.iter().filter(|p| p.input || p.output) {
        println!("{p:?}");
    }
    println!("{} processes", all.len());
}
