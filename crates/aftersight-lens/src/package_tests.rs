//! Package, trust, install, update, revocation and uninstall tests (P2-16).
//!
//! Packages are built here with the crate's own writer and signed with test
//! keys made from fixed bytes (never real publisher keys). The manager runs
//! against the real encrypted database.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use aftersight_config::LensSettings;
use aftersight_core::{LensId, TestClock};
use aftersight_crypto::{derive_key, KeyClass, MasterKey};
use aftersight_db::CaptureDb;
use ed25519_dalek::SigningKey;

use crate::package::manifest::{Manifest, Trigger};
use crate::package::revocation::{sign_revocation_list, FetchError, RevocationFetcher};
use crate::package::sign::{fingerprint, sign_entries, PublisherKey};
use crate::package::tar::{self, Entry};
use crate::package::{check_imports, icon, KnownPublisher, PackageError, Signer, VerifiedPackage};
use crate::tests::{
    bytes, command, egress_import, governor, open_capture_db, rust_guest, storage_import, Services,
    Wat, NOW_MS,
};
use crate::{
    Capability, ComponentCache, DbRunRecorder, LensEngine, LensManager, LensRuntime, ManagerConfig,
    PlanKind, RISK_EXFILTRATION, RISK_UNSIGNED,
};

// ---------------------------------------------------------------- fixtures

fn signing_key(seed: u8) -> SigningKey {
    SigningKey::from_bytes(&[seed; 32])
}

fn public(key: &SigningKey) -> PublisherKey {
    PublisherKey::from_bytes(&key.verifying_key().to_bytes()).expect("valid test key")
}

fn host() -> semver::Version {
    semver::Version::new(0, 3, 0)
}

const READ_AND_SUGGEST: &str = r#"
[[capabilities]]
name = "read:screen"
purpose = "Reads the text of one frame to quote it back to you."

[[capabilities]]
name = "suggest"
purpose = "Shows you one suggestion with what it read."
"#;

fn manifest(publisher: Option<&str>, version: &str, capabilities: &str) -> String {
    let publisher = publisher.map_or_else(String::new, |id| format!("publisher = \"{id}\"\n"));
    format!(
        r#"id = "com.example.hello"
name = "Hello"
version = "{version}"
{publisher}description = "Says hello with the text of a frame."
min_host_version = "0.1.0"
wit_version = "0.1.0"
triggers = ["manual"]
{capabilities}"#
    )
}

/// A package of `files`, signed by `key` when given.
fn package_of(files: Vec<Entry>, key: Option<&SigningKey>) -> Vec<u8> {
    let mut entries = files;
    if let Some(key) = key {
        let signature = sign_entries(key, &entries);
        entries.push(Entry { name: "signature", data: signature });
    }
    tar::write(&entries).expect("package")
}

fn files(manifest: &str, component: &[u8]) -> Vec<Entry> {
    vec![
        Entry { name: "manifest.toml", data: manifest.as_bytes().to_vec() },
        Entry { name: "component.wasm", data: component.to_vec() },
        Entry { name: "README.md", data: b"# Hello\n\nSays hello.\n".to_vec() },
    ]
}

fn signed_hello(key: &SigningKey, version: &str, capabilities: &str) -> Vec<u8> {
    let id = public(key).key_id();
    package_of(files(&manifest(Some(&id), version, capabilities), rust_guest()), Some(key))
}

fn known(key: &SigningKey) -> Vec<KnownPublisher> {
    vec![KnownPublisher { key: public(key), builtin: false, display_name: "Example".to_owned() }]
}

fn open(bytes: &[u8], key: &SigningKey) -> Result<VerifiedPackage, PackageError> {
    VerifiedPackage::open(bytes, &known(key), false, &host())
}

/// Rewrites the first header's checksum after a test edits it.
fn rechecksum(block: &mut [u8]) {
    block[148..156].copy_from_slice(b"        ");
    let sum: u32 = block[..512].iter().map(|&b| u32::from(b)).sum();
    let text = format!("{sum:06o}\0 ");
    block[148..156].copy_from_slice(text.as_bytes());
}

fn tiny_png(width: u32, height: u32, text: Option<&str>) -> Vec<u8> {
    let mut out = Vec::new();
    let mut encoder = png::Encoder::new(&mut out, width, height);
    encoder.set_color(png::ColorType::Rgb);
    encoder.set_depth(png::BitDepth::Eight);
    if let Some(text) = text {
        encoder.add_text_chunk("Comment".to_owned(), text.to_owned()).expect("text");
    }
    let mut writer = encoder.write_header().expect("header");
    let pixels = vec![0x80u8; (width * height * 3) as usize];
    writer.write_image_data(&pixels).expect("data");
    writer.finish().expect("finish");
    out
}

// ------------------------------------------------------------------- tar

#[test]
fn packages_are_deterministic_and_round_trip() {
    let entries = files(&manifest(None, "1.0.0", ""), b"\0asm");
    let mut reversed = entries.clone();
    reversed.reverse();
    let one = tar::write(&entries).expect("write");
    assert_eq!(one, tar::write(&reversed).expect("write"), "order of input does not matter");
    let read = tar::read(&one).expect("read");
    let names: Vec<&str> = read.iter().map(|e| e.name).collect();
    assert_eq!(names, ["README.md", "component.wasm", "manifest.toml"]);
    assert_eq!(read[1].data, b"\0asm");
    assert_eq!(tar::write(&read).expect("rewrite"), one);
}

#[test]
fn tar_entries_with_paths_links_or_extensions_are_refused() {
    let good = tar::write(&files(&manifest(None, "1.0.0", ""), b"\0asm")).expect("write");
    let edit = |f: &dyn Fn(&mut [u8])| {
        let mut bytes = good.clone();
        f(&mut bytes[..512]);
        rechecksum(&mut bytes[..512]);
        tar::read(&bytes).err()
    };
    let name = |text: &'static [u8]| {
        move |block: &mut [u8]| {
            block[..100].fill(0);
            block[..text.len()].copy_from_slice(text);
        }
    };
    assert_eq!(edit(&name(b"../README.md")), Some(PackageError::PathTraversal));
    assert_eq!(edit(&name(b"/etc/passwd")), Some(PackageError::PathTraversal));
    assert_eq!(edit(&name(b"lens/README.md")), Some(PackageError::PathTraversal));
    assert_eq!(edit(&name(b"..\\README.md")), Some(PackageError::PathTraversal));
    assert_eq!(edit(&name(b"evil.sh")), Some(PackageError::UnknownEntry));
    assert_eq!(edit(&|b| b[156] = b'2'), Some(PackageError::Link), "symlink");
    assert_eq!(edit(&|b| b[156] = b'1'), Some(PackageError::Link), "hard link");
    assert_eq!(edit(&|b| b[157] = b'x'), Some(PackageError::Link), "link name");
    assert_eq!(edit(&|b| b[156] = b'5'), Some(PackageError::UnknownEntry), "directory");
    assert_eq!(edit(&|b| b[156] = b'x'), Some(PackageError::UnknownEntry), "pax header");
    assert_eq!(edit(&|b| b[156] = b'L'), Some(PackageError::UnknownEntry), "GNU long name");
    assert_eq!(edit(&|b| b[345] = b'a'), Some(PackageError::PathTraversal), "ustar prefix");
    assert_eq!(
        edit(&|b| b[136..147].copy_from_slice(b"00000000001")),
        Some(PackageError::NotCanonical),
        "mtime"
    );
    assert_eq!(
        edit(&|b| b[100..107].copy_from_slice(b"0000755")),
        Some(PackageError::NotCanonical),
        "mode"
    );
    assert_eq!(edit(&|b| b[265] = b'r'), Some(PackageError::NotCanonical), "user name");
    // A bad checksum, without fixing it.
    let mut bad = good.clone();
    bad[0] = b'X';
    assert_eq!(tar::read(&bad).err(), Some(PackageError::BadTar));
    // Truncated, trailing data, not block-sized, too large.
    // One end block missing; cut inside an entry.
    assert_eq!(tar::read(&good[..good.len() - 512]).err(), Some(PackageError::NotCanonical));
    assert_eq!(tar::read(&good[..1024]).err(), Some(PackageError::BadTar));
    let mut trailing = good.clone();
    trailing.extend_from_slice(&[0u8; 512]);
    assert_eq!(tar::read(&trailing).err(), Some(PackageError::NotCanonical));
    assert_eq!(tar::read(&good[..good.len() - 1]).err(), Some(PackageError::BadTar));
    assert_eq!(
        tar::read(&vec![0; tar::MAX_PACKAGE_BYTES + 512]).err(),
        Some(PackageError::TooLarge)
    );
    // Unsorted and duplicate entries.
    let mut entries = tar::read(&good).expect("read");
    let first = entries.remove(0);
    let mut unsorted = Vec::new();
    for entry in entries.iter().chain(std::iter::once(&first)) {
        let one = tar::write(std::slice::from_ref(entry)).expect("one");
        unsorted.extend_from_slice(&one[..one.len() - 1024]);
    }
    unsorted.extend_from_slice(&[0; 1024]);
    assert_eq!(tar::read(&unsorted).err(), Some(PackageError::NotCanonical));
    let twice = vec![first.clone(), first];
    assert_eq!(tar::write(&twice).err(), Some(PackageError::Duplicate));
}

// -------------------------------------------------------------- manifest

#[test]
fn a_valid_manifest_parses_with_its_purposes() {
    let id = "0123456789abcdef0123456789abcdef";
    let text = manifest(Some(id), "1.2.3-beta.1", READ_AND_SUGGEST);
    let parsed = Manifest::parse(text.as_bytes()).expect("parses");
    assert_eq!(parsed.id, "com.example.hello");
    assert_eq!(parsed.version.to_string(), "1.2.3-beta.1");
    assert_eq!(parsed.publisher.as_deref(), Some(id));
    assert_eq!(parsed.triggers, [Trigger::Manual]);
    assert_eq!(parsed.capabilities.len(), 2);
    assert_eq!(parsed.capabilities[0].capability, Capability::ReadScreen);
    assert!(parsed.capabilities[0].purpose.starts_with("Reads the text"));
    assert!(!parsed.capabilities[0].optional);
    let json: serde_json::Value = serde_json::from_str(&parsed.to_json()).expect("json");
    assert_eq!(json["capabilities"][1]["capability"], "suggest");
    assert_eq!(json["version"], "1.2.3-beta.1");
}

#[test]
fn manifests_are_refused_field_by_field() {
    let cap = |name: &str| format!("[[capabilities]]\nname = \"{name}\"\npurpose = \"Needed.\"\n");
    let base = |version: &str, caps: &str| manifest(None, version, caps);
    let cases: Vec<(String, PackageError)> = vec![
        (base("1.0", ""), PackageError::Manifest("version")),
        (base("1.0.0+build.5", ""), PackageError::Manifest("version")),
        (base("1.0.0", &cap("egress:*.example.com")), PackageError::Manifest("capability")),
        (base("1.0.0", &cap("egress:10.0.0.1")), PackageError::Manifest("capability")),
        (base("1.0.0", &cap("read:everything")), PackageError::Manifest("capability")),
        (base("1.0.0", &cap("act:send-email")), PackageError::ReservedCapability),
        (base("1.0.0", &cap("act-click")), PackageError::ReservedCapability),
        (
            base("1.0.0", &format!("{}{}", cap("storage"), cap("storage"))),
            PackageError::Manifest("capability_duplicate"),
        ),
        (
            base("1.0.0", "[[capabilities]]\nname = \"storage\"\npurpose = \"<b>bold</b>\"\n"),
            PackageError::Manifest("purpose"),
        ),
        (
            base("1.0.0", "[[capabilities]]\nname = \"storage\"\npurpose = \"\"\n"),
            PackageError::Manifest("purpose"),
        ),
        (
            base(
                "1.0.0",
                "[[capabilities]]\nname = \"storage\"\npurpose = \"x\"\nscope = \"all\"\n",
            ),
            PackageError::Manifest("toml"),
        ),
        (
            base("1.0.0", "").replace("triggers = [\"manual\"]", "triggers = [\"schedule:daily\"]"),
            PackageError::Manifest("trigger_schedule"),
        ),
        (
            base("1.0.0", "").replace("triggers = [\"manual\"]", "triggers = []"),
            PackageError::Manifest("triggers"),
        ),
        (
            base("1.0.0", "").replace("triggers = [\"manual\"]", "triggers = [\"boot\"]"),
            PackageError::Manifest("toml"),
        ),
        (base("1.0.0", "").replace("com.example.hello", "Hello"), PackageError::Manifest("id")),
        (
            base("1.0.0", "").replace("com.example.hello", "com..hello"),
            PackageError::Manifest("id"),
        ),
        (
            base("1.0.0", "").replace("com.example.hello", "9com.example"),
            PackageError::Manifest("id"),
        ),
        (
            base("1.0.0", "").replace("name = \"Hello\"", "name = \"Hello\u{202e}olleh\""),
            PackageError::Manifest("name"),
        ),
        (
            base("1.0.0", "").replace("wit_version = \"0.1.0\"", "wit_version = \"0.2.0\""),
            PackageError::WitVersion,
        ),
        (
            base("1.0.0", "").replace("min_host_version = \"0.1.0\"", "min_host_version = \"x\""),
            PackageError::Manifest("min_host_version"),
        ),
        (
            format!("{}homepage = \"https://example.com\"\n", base("1.0.0", "")),
            PackageError::Manifest("toml"),
        ),
        (
            format!("{}deep = {}{}\n", base("1.0.0", ""), "[".repeat(64), "]".repeat(64)),
            PackageError::Manifest("nesting"),
        ),
        (format!("{}# {}\n", base("1.0.0", ""), "x".repeat(17_000)), PackageError::TooLarge),
        (
            base("1.0.0", "")
                .replace("version = \"1.0.0\"", "version = \"1.0.0\"\npublisher = \"ABC\""),
            PackageError::Manifest("publisher"),
        ),
    ];
    for (text, expected) in cases {
        assert_eq!(Manifest::parse(text.as_bytes()).err(), Some(expected), "{text}");
    }
    let five_hosts: String = (0..5).map(|n| cap(&format!("egress:h{n}.example.com"))).collect();
    assert_eq!(
        Manifest::parse(base("1.0.0", &five_hosts).as_bytes()).err(),
        Some(PackageError::Manifest("egress_hosts"))
    );
    assert!(Manifest::parse(b"\xff\xfe").is_err());
}

// -------------------------------------------------------------- signing

#[test]
fn any_flipped_byte_in_a_signed_entry_is_refused() {
    let key = signing_key(1);
    let package = signed_hello(&key, "1.0.0", READ_AND_SUGGEST);
    let verified = open(&package, &key).expect("verifies");
    assert!(matches!(verified.signer, Signer::Trusted { .. }));
    assert_eq!(verified.wasm_sha256, crate::wasm_sha256(rust_guest()));
    let entries = tar::read(&package).expect("read");
    for target in ["manifest.toml", "component.wasm", "README.md", "signature"] {
        let mut edited = entries.clone();
        let entry = edited.iter_mut().find(|e| e.name == target).expect("entry");
        let middle = entry.data.len() / 2;
        entry.data[middle] ^= 0x01;
        let rebuilt = tar::write(&edited).expect("write");
        assert_eq!(open(&rebuilt, &key).err(), Some(PackageError::Signature), "{target}");
    }
    // An added entry is not covered by the signature either.
    let mut added = entries.clone();
    added.push(Entry { name: "icon.png", data: tiny_png(8, 8, None) });
    assert_eq!(
        open(&tar::write(&added).expect("write"), &key).err(),
        Some(PackageError::Signature)
    );
}

#[test]
fn only_trusted_keys_verify_and_the_manifest_must_name_the_signer() {
    let key = signing_key(1);
    let other = signing_key(2);
    let package = signed_hello(&key, "1.0.0", READ_AND_SUGGEST);
    assert_eq!(open(&package, &other).err(), Some(PackageError::UntrustedPublisher));
    assert_eq!(
        VerifiedPackage::open(&package, &[], true, &host()).err(),
        Some(PackageError::UntrustedPublisher)
    );
    // Signed by `key`, but the manifest claims `other` as its publisher.
    let lie = manifest(Some(&public(&other).key_id()), "1.0.0", READ_AND_SUGGEST);
    let mislabeled = package_of(files(&lie, rust_guest()), Some(&key));
    assert_eq!(open(&mislabeled, &key).err(), Some(PackageError::Signature));
    // A built-in key verifies as first-party.
    let builtin =
        [KnownPublisher { key: public(&key), builtin: true, display_name: "x".to_owned() }];
    let first = VerifiedPackage::open(&package, &builtin, false, &host()).expect("first party");
    assert_eq!(first.signer, Signer::FirstParty { key_id: public(&key).key_id() });
    // Keys: hex only, valid points, no weak keys; fingerprint in groups.
    assert_eq!(PublisherKey::from_hex("zz").err(), Some(PackageError::BadKey));
    let identity = "0100000000000000000000000000000000000000000000000000000000000000";
    assert_eq!(PublisherKey::from_hex(identity).err(), Some(PackageError::BadKey), "small order");
    let id = public(&key).key_id();
    let shown = fingerprint(&id);
    assert_eq!(shown.len(), 39);
    assert_eq!(shown.replace(' ', "").to_ascii_lowercase(), id);
    assert!(PublisherKey::first_party().is_none(), "the compiled-in key is unset in the repo");
}

#[test]
fn unsigned_packages_need_the_setting_and_name_no_publisher() {
    let key = signing_key(1);
    let unsigned =
        package_of(files(&manifest(None, "1.0.0", READ_AND_SUGGEST), rust_guest()), None);
    assert_eq!(open(&unsigned, &key).err(), Some(PackageError::UnsignedRefused));
    let opened = VerifiedPackage::open(&unsigned, &[], true, &host()).expect("allowed");
    assert_eq!(opened.signer, Signer::Unsigned);
    // Claims a publisher but carries no signature.
    let claims = manifest(Some(&public(&key).key_id()), "1.0.0", READ_AND_SUGGEST);
    let claimed = package_of(files(&claims, rust_guest()), None);
    assert_eq!(
        VerifiedPackage::open(&claimed, &known(&key), true, &host()).err(),
        Some(PackageError::Signature)
    );
    // Needs a newer host.
    let newer = manifest(None, "1.0.0", "")
        .replace("min_host_version = \"0.1.0\"", "min_host_version = \"9.0.0\"");
    let future = package_of(files(&newer, rust_guest()), None);
    assert_eq!(
        VerifiedPackage::open(&future, &[], true, &host()).err(),
        Some(PackageError::HostTooOld)
    );
    // Required entries.
    let mut no_readme = files(&manifest(None, "1.0.0", ""), rust_guest());
    no_readme.retain(|e| e.name != "README.md");
    assert_eq!(
        VerifiedPackage::open(&package_of(no_readme, None), &[], true, &host()).err(),
        Some(PackageError::Missing("README.md"))
    );
}

// ----------------------------------------------------------------- icons

#[test]
fn icons_are_re_encoded_without_the_publishers_chunks() {
    let original = tiny_png(16, 16, Some("tracking-id-7731"));
    assert!(original.windows(4).any(|w| w == b"tEXt"));
    let clean = icon::reencode(&original).expect("icon");
    assert!(!clean.windows(4).any(|w| w == b"tEXt"), "text chunk dropped");
    assert!(!clean.windows(16).any(|w| w == b"tracking-id-7731"));
    let decoded = png::Decoder::new(std::io::Cursor::new(&clean)).read_info().expect("valid png");
    assert_eq!((decoded.info().width, decoded.info().height), (16, 16));
    assert_eq!(decoded.info().color_type, png::ColorType::Rgba);
    assert_eq!(icon::reencode(&tiny_png(257, 4, None)).err(), Some(PackageError::Icon));
    assert_eq!(icon::reencode(b"\x89PNG\r\n\x1a\nnot really").err(), Some(PackageError::Icon));
    assert_eq!(
        icon::reencode(&vec![0; icon::ICON_MAX_BYTES + 1]).err(),
        Some(PackageError::TooLarge)
    );
    let mut entries = files(&manifest(None, "1.0.0", ""), rust_guest());
    entries.push(Entry { name: "icon.png", data: original });
    let opened =
        VerifiedPackage::open(&package_of(entries, None), &[], true, &host()).expect("opens");
    assert_eq!(opened.icon, Some(clean));
}

// ------------------------------------------------- imports vs capabilities

fn with_import(import: &str, capabilities: &str) -> VerifiedPackage {
    let component = bytes(&Wat { imports: import, body: "(nop)", ..Wat::default() });
    let package = package_of(files(&manifest(None, "1.0.0", capabilities), &component), None);
    VerifiedPackage::open(&package, &[], true, &host()).expect("opens")
}

#[test]
fn a_component_may_import_only_what_its_capabilities_cover() {
    let engine = LensEngine::new().expect("engine");
    let egress = egress_import();
    let storage = storage_import();
    let egress_cap =
        "[[capabilities]]\nname = \"egress:api.example.com\"\npurpose = \"Sends a summary.\"\n";
    let storage_cap =
        "[[capabilities]]\nname = \"storage\"\npurpose = \"Remembers what it saw.\"\n";
    assert_eq!(
        check_imports(&engine, &with_import(&egress, "")).err(),
        Some(PackageError::ImportsExceedCapabilities)
    );
    assert_eq!(
        check_imports(&engine, &with_import(&egress, storage_cap)).err(),
        Some(PackageError::ImportsExceedCapabilities)
    );
    assert_eq!(
        check_imports(&engine, &with_import(&storage, "")).err(),
        Some(PackageError::ImportsExceedCapabilities)
    );
    assert!(check_imports(&engine, &with_import(&egress, egress_cap)).is_ok());
    assert!(check_imports(&engine, &with_import(&storage, storage_cap)).is_ok());
    // The Rust guest imports query, suggest and clock.
    let guest = package_of(files(&manifest(None, "1.0.0", ""), rust_guest()), None);
    let guest = VerifiedPackage::open(&guest, &[], true, &host()).expect("opens");
    assert_eq!(check_imports(&engine, &guest).err(), Some(PackageError::ImportsExceedCapabilities));
    let filesystem = r#"(import "wasi:filesystem/types@0.2.6" (instance))"#;
    assert_eq!(
        check_imports(&engine, &with_import(filesystem, egress_cap)).err(),
        Some(PackageError::Component)
    );
}

// --------------------------------------------------------------- manager

struct Fetcher {
    lists: Mutex<HashMap<String, Vec<u8>>>,
    calls: Mutex<u32>,
}

impl RevocationFetcher for Fetcher {
    fn fetch(&self, url: &str) -> Result<Vec<u8>, FetchError> {
        *self.calls.lock().expect("calls") += 1;
        self.lists.lock().expect("lists").get(url).cloned().ok_or(FetchError::Unavailable)
    }
}

struct Rig {
    tokio: tokio::runtime::Runtime,
    _dir: tempfile::TempDir,
    db: CaptureDb,
    engine: LensEngine,
    manager: LensManager,
    key: SigningKey,
}

fn rig_with(first_party: Option<PublisherKey>) -> Rig {
    let tokio = tokio::runtime::Runtime::new().expect("tokio");
    let dir = tempfile::tempdir().expect("tempdir");
    let db = {
        let _entered = tokio.enter();
        std::fs::create_dir_all(dir.path().join("db")).expect("db dir");
        open_capture_db(&dir.path().join("db"))
    };
    let engine = LensEngine::new().expect("engine");
    let cache = ComponentCache::new(dir.path().join("cache")).expect("cache");
    let master = MasterKey::generate().expect("rng");
    let lens_root = Arc::new(derive_key(&master, KeyClass::LensRoot, b"").expect("root"));
    let manager = LensManager::new(
        engine.clone(),
        cache,
        db.writer().clone(),
        db.reader().clone(),
        Arc::new(TestClock::new(NOW_MS)),
        ManagerConfig {
            packages_dir: dir.path().join("lenses"),
            lens_root,
            host_version: host(),
            first_party,
            first_party_revocation_url: None,
        },
    );
    Rig { tokio, _dir: dir, db, engine, manager, key: signing_key(1) }
}

fn rig() -> Rig {
    let rig = rig_with(None);
    let key = public(&rig.key);
    assert!(rig
        .tokio
        .block_on(rig.manager.trust_publisher(
            &key,
            "Example Lenses",
            Some("https://lenses.example.com/revoked.txt")
        ))
        .expect("trust"));
    rig
}

impl Rig {
    fn install(&self, package: &[u8], granted: &[Capability]) -> Result<LensId, PackageError> {
        self.tokio.block_on(async {
            let plan = self.manager.inspect(package, &LensSettings::default()).await?;
            self.manager.install(&plan, granted).await
        })
    }

    fn row(&self, lens: LensId) -> Option<aftersight_db::LensRow> {
        self.tokio.block_on(self.db.reader().lens(lens.as_raw())).expect("row")
    }

    /// Loads the installed lens and runs the guest's `clock` command.
    fn runs(&self, lens: LensId) -> bool {
        let Ok(loaded) = self.tokio.block_on(self.manager.load(lens, &LensSettings::default()))
        else {
            return false;
        };
        let runtime = LensRuntime::new(
            self.engine.clone(),
            governor(2),
            Arc::new(DbRunRecorder::new(self.db.writer().clone(), self.tokio.handle().clone())),
            Arc::new(Services::default()),
            Arc::new(TestClock::new(NOW_MS)),
            &LensSettings::default(),
        );
        let report = runtime.run(&loaded, command("clock"));
        report.outcome == aftersight_db::LensRunOutcome::Ok && report.error_code.is_none()
    }
}

fn read_and_suggest() -> Vec<Capability> {
    vec![Capability::ReadScreen, Capability::Suggest]
}

#[test]
fn install_shows_purposes_stores_an_encrypted_package_and_grants_the_consent() {
    let rig = rig();
    let optional = format!(
        "{READ_AND_SUGGEST}\n[[capabilities]]\nname = \"storage\"\npurpose = \"Remembers what it said.\"\noptional = true\n"
    );
    let package = signed_hello(&rig.key, "1.0.0", &optional);
    let plan =
        rig.tokio.block_on(rig.manager.inspect(&package, &LensSettings::default())).expect("plan");
    assert_eq!(plan.kind, PlanKind::Install);
    assert_eq!(plan.fingerprint, Some(fingerprint(&public(&rig.key).key_id())));
    let shown: Vec<(String, bool, bool)> = plan
        .consent
        .iter()
        .map(|item| (item.capability.to_string(), item.optional, item.grantable))
        .collect();
    assert_eq!(
        shown,
        [
            ("read:screen".to_owned(), false, true),
            ("suggest".to_owned(), false, true),
            ("storage".to_owned(), true, true),
        ]
    );
    assert!(plan.consent.iter().all(|item| !item.purpose.is_empty()));
    assert!(!plan.residual_risk.contains(&RISK_EXFILTRATION), "no egress");

    // Consent must cover every required capability and nothing undeclared.
    let install = |granted: &[Capability]| rig.tokio.block_on(rig.manager.install(&plan, granted));
    assert_eq!(install(&[Capability::ReadScreen]).err(), Some(PackageError::ConsentMismatch));
    let undeclared = [Capability::ReadScreen, Capability::Suggest, Capability::ReadAudio];
    assert_eq!(install(&undeclared).err(), Some(PackageError::ConsentMismatch));
    // The user unticks the optional `storage`.
    let lens = install(&read_and_suggest()).expect("installs");
    let row = rig.row(lens).expect("row");
    assert_eq!(row.state, "enabled");
    assert_eq!(row.granted_caps_json, r#"["read:screen","suggest"]"#);
    assert_eq!(row.publisher_key_id, Some(public(&rig.key).key_id()));
    assert_eq!(row.wrapped_key.as_ref().map(Vec::len), Some(73));
    assert_eq!(install(&read_and_suggest()).err(), Some(PackageError::AlreadyInstalled));

    // The stored package is ASM1 under the lens key: no plaintext entries.
    let stored = std::fs::read(rig.manager.package_path(lens, &row.wasm_sha256)).expect("file");
    assert_eq!(&stored[..4], b"ASM1");
    assert_eq!(stored[5], 3, "lens-package content type");
    for marker in [b"manifest.toml".as_slice(), b"\0asm", b"com.example.hello", b"ustar"] {
        assert!(!stored.windows(marker.len()).any(|w| w == marker), "{marker:?}");
    }
    assert!(rig.runs(lens));
    let granted =
        rig.tokio.block_on(rig.manager.load(lens, &LensSettings::default())).expect("load");
    assert!(!granted.is_quarantined());
}

#[test]
fn a_package_whose_component_imports_egress_without_the_capability_is_refused() {
    let rig = rig();
    let component = bytes(&Wat { imports: &egress_import(), body: "(nop)", ..Wat::default() });
    let id = public(&rig.key).key_id();
    let package = package_of(files(&manifest(Some(&id), "1.0.0", ""), &component), Some(&rig.key));
    assert_eq!(rig.install(&package, &[]).err(), Some(PackageError::ImportsExceedCapabilities));
    assert_eq!(rig.tokio.block_on(rig.db.reader().lenses()).expect("lenses"), []);
}

#[test]
fn unsigned_lenses_install_only_when_allowed_and_never_get_egress_audio_or_people() {
    let rig = rig();
    let unsigned =
        package_of(files(&manifest(None, "1.0.0", READ_AND_SUGGEST), rust_guest()), None);
    assert_eq!(
        rig.install(&unsigned, &read_and_suggest()).err(),
        Some(PackageError::UnsignedRefused)
    );
    let allow = LensSettings { allow_unsigned: true, ..LensSettings::default() };
    // A required egress capability can never be granted: refused at inspect.
    let egress = format!("{READ_AND_SUGGEST}\n[[capabilities]]\nname = \"egress:api.example.com\"\npurpose = \"Sends it.\"\n");
    let wants_egress = package_of(files(&manifest(None, "1.0.0", &egress), rust_guest()), None);
    let refused = rig.tokio.block_on(rig.manager.inspect(&wants_egress, &allow)).err();
    assert_eq!(refused, Some(PackageError::NotGrantable));
    // Optional audio: shown as not grantable, and refused if ticked anyway.
    let audio = format!("{READ_AND_SUGGEST}\n[[capabilities]]\nname = \"read:audio\"\npurpose = \"Quotes meetings.\"\noptional = true\n");
    let optional_audio = package_of(files(&manifest(None, "1.0.0", &audio), rust_guest()), None);
    let plan = rig.tokio.block_on(rig.manager.inspect(&optional_audio, &allow)).expect("plan");
    assert!(plan.residual_risk.contains(&RISK_UNSIGNED));
    let audio_item =
        plan.consent.iter().find(|i| i.capability == Capability::ReadAudio).expect("item");
    assert!(!audio_item.grantable);
    let mut with_audio = read_and_suggest();
    with_audio.push(Capability::ReadAudio);
    assert_eq!(
        rig.tokio.block_on(rig.manager.install(&plan, &with_audio)).err(),
        Some(PackageError::NotGrantable)
    );
    let lens =
        rig.tokio.block_on(rig.manager.install(&plan, &read_and_suggest())).expect("installs");
    assert_eq!(rig.row(lens).expect("row").publisher_key_id, None);
    assert!(rig.runs(lens));
}

#[test]
fn updates_need_the_same_key_a_newer_version_and_reconsent_for_new_hosts() {
    let rig = rig();
    let lens = rig
        .install(&signed_hello(&rig.key, "1.0.0", READ_AND_SUGGEST), &read_and_suggest())
        .expect("v1");
    let inspect =
        |package: &[u8]| rig.tokio.block_on(rig.manager.inspect(package, &LensSettings::default()));

    // Same capabilities: no re-consent, grants carry over.
    let plan = inspect(&signed_hello(&rig.key, "1.1.0", READ_AND_SUGGEST)).expect("plan");
    let PlanKind::Update { needs_reconsent, ref carried, .. } = plan.kind else { panic!("update") };
    assert!(!needs_reconsent);
    assert_eq!(carried, &read_and_suggest());
    rig.tokio.block_on(rig.manager.update(&plan, None)).expect("updates");
    assert_eq!(rig.row(lens).expect("row").version, "1.1.0");

    // Downgrade, same version and another publisher are refused.
    assert_eq!(
        inspect(&signed_hello(&rig.key, "1.0.5", READ_AND_SUGGEST)).err(),
        Some(PackageError::Downgrade)
    );
    assert_eq!(
        inspect(&signed_hello(&rig.key, "1.1.0", READ_AND_SUGGEST)).err(),
        Some(PackageError::Downgrade)
    );
    let other = signing_key(2);
    rig.tokio.block_on(rig.manager.trust_publisher(&public(&other), "Other", None)).expect("trust");
    assert_eq!(
        inspect(&signed_hello(&other, "2.0.0", READ_AND_SUGGEST)).err(),
        Some(PackageError::PublisherChanged)
    );

    // A new egress host needs re-consent; until then 1.1.0 keeps running.
    let egress = format!("{READ_AND_SUGGEST}\n[[capabilities]]\nname = \"egress:api.example.com\"\npurpose = \"Sends a summary to your notes app.\"\n");
    let plan = inspect(&signed_hello(&rig.key, "1.2.0", &egress)).expect("plan");
    let PlanKind::Update { needs_reconsent, ref added, .. } = plan.kind else { panic!("update") };
    assert!(needs_reconsent);
    assert_eq!(added, &[Capability::Egress("api.example.com".to_owned())]);
    assert!(plan.residual_risk.contains(&RISK_EXFILTRATION));
    assert!(plan.consent.iter().any(|item| item.new_in_update));
    assert_eq!(
        rig.tokio.block_on(rig.manager.update(&plan, None)).err(),
        Some(PackageError::ConsentMismatch)
    );
    let before = rig.row(lens).expect("row");
    assert_eq!(before.version, "1.1.0");
    assert!(rig.runs(lens), "the old version keeps running");
    let mut approved = read_and_suggest();
    approved.push(Capability::Egress("api.example.com".to_owned()));
    rig.tokio.block_on(rig.manager.update(&plan, Some(&approved))).expect("re-consented");
    let after = rig.row(lens).expect("row");
    assert_eq!(after.version, "1.2.0");
    assert!(after.granted_caps_json.contains("egress:api.example.com"));
    assert_eq!(
        rig.tokio.block_on(rig.manager.update(&plan, Some(&approved))).err(),
        Some(PackageError::Stale)
    );
    assert!(rig.runs(lens));
}

#[test]
fn a_signed_revocation_list_quarantines_the_lens_with_a_reason() {
    let rig = rig();
    let lens = rig
        .install(&signed_hello(&rig.key, "1.0.0", READ_AND_SUGGEST), &read_and_suggest())
        .expect("v1");
    let id = public(&rig.key).key_id();
    let body = |sequence: u32, version: &str| {
        format!(
            "publisher = \"{id}\"\nsequence = {sequence}\n\n[[revoked]]\nid = \"com.example.hello\"\nversions = [\"{version}\"]\nreason = \"malware\"\n"
        )
    };
    let url = "https://lenses.example.com/revoked.txt".to_owned();
    let fetcher = Fetcher { lists: Mutex::new(HashMap::new()), calls: Mutex::new(0) };
    let check = || rig.tokio.block_on(rig.manager.check_revocations(&fetcher)).expect("check");

    // Signed by another key: refused, nothing changes.
    fetcher
        .lists
        .lock()
        .expect("lists")
        .insert(url.clone(), sign_revocation_list(&signing_key(3), &body(1, "1.0.0")));
    assert_eq!(check()[0].result, Err("signature"));
    // A list for another version: applied, nothing quarantined.
    fetcher
        .lists
        .lock()
        .expect("lists")
        .insert(url.clone(), sign_revocation_list(&rig.key, &body(1, "0.9.0")));
    assert_eq!(check()[0].result, Ok(vec![]));
    assert!(rig.runs(lens));
    // The installed version: quarantined with the reason.
    fetcher
        .lists
        .lock()
        .expect("lists")
        .insert(url.clone(), sign_revocation_list(&rig.key, &body(2, "1.0.0")));
    assert_eq!(check()[0].result, Ok(vec![lens]));
    let row = rig.row(lens).expect("row");
    assert_eq!(
        (row.state.as_str(), row.state_reason.as_deref()),
        ("quarantined", Some("revoked:malware"))
    );
    let loaded =
        rig.tokio.block_on(rig.manager.load(lens, &LensSettings::default())).expect("load");
    assert!(loaded.is_quarantined());
    assert!(!rig.runs(lens));
    // Replaying the same list does nothing; enable does not lift it.
    assert_eq!(check()[0].result, Err("stale"));
    assert!(!rig.tokio.block_on(rig.manager.set_enabled(lens, true)).expect("enable"));
    assert_eq!(*fetcher.calls.lock().expect("calls"), 4, "fetched only when checked");
}

#[test]
fn uninstall_shreds_the_key_and_deletes_files_storage_and_suggestions() {
    let rig = rig();
    for keep in [false, true] {
        let lens = rig
            .install(&signed_hello(&rig.key, "1.0.0", READ_AND_SUGGEST), &read_and_suggest())
            .expect("install");
        let row = rig.row(lens).expect("row");
        let files = rig.manager.lens_files(lens);
        assert!(files.exists());
        let settings =
            LensSettings { keep_suggestions_on_uninstall: keep, ..LensSettings::default() };
        let tally = rig
            .tokio
            .block_on(rig.manager.uninstall(lens, &settings))
            .expect("uninstall")
            .expect("existed");
        assert_eq!(tally.suggestions_deleted + tally.suggestions_kept, 0);
        assert!(rig.row(lens).is_none());
        assert!(!files.exists(), "package files deleted");
        assert!(!rig.manager.package_path(lens, &row.wasm_sha256).exists());
        assert!(rig.tokio.block_on(rig.manager.load(lens, &LensSettings::default())).is_err());
        assert!(rig
            .tokio
            .block_on(rig.manager.uninstall(lens, &settings))
            .expect("again")
            .is_none());
    }
    // The publisher can now be removed; it could not while a lens used it.
    let key_id = public(&rig.key).key_id();
    assert_eq!(
        rig.tokio.block_on(rig.manager.untrust_publisher(&key_id)).expect("untrust"),
        aftersight_db::PublisherRemoval::Removed
    );
}

#[test]
fn the_first_party_key_is_recorded_as_builtin_and_cannot_be_removed() {
    let key = signing_key(4);
    let rig = rig_with(Some(public(&key)));
    rig.tokio.block_on(rig.manager.ensure_first_party()).expect("builtin");
    rig.tokio.block_on(rig.manager.ensure_first_party()).expect("idempotent");
    let rows = rig.tokio.block_on(rig.db.reader().trusted_publishers()).expect("rows");
    assert_eq!(rows.len(), 1);
    assert_eq!(
        (rows[0].added_by.as_str(), rows[0].key_id.clone()),
        ("builtin", public(&key).key_id())
    );
    let package = signed_hello(&key, "1.0.0", READ_AND_SUGGEST);
    let plan =
        rig.tokio.block_on(rig.manager.inspect(&package, &LensSettings::default())).expect("plan");
    assert!(matches!(plan.package.signer, Signer::FirstParty { .. }));
    assert_eq!(
        rig.tokio.block_on(rig.manager.untrust_publisher(&public(&key).key_id())).expect("untrust"),
        aftersight_db::PublisherRemoval::Builtin
    );
    let lens =
        rig.tokio.block_on(rig.manager.install(&plan, &read_and_suggest())).expect("install");
    assert!(rig.runs(lens));
}

/// A seed file's name and bytes.
type Seed = (&'static str, Vec<u8>);

/// Writes seed inputs for the lens fuzz targets into `fuzz/corpus/lens_*`.
/// Run with `cargo test -p aftersight-lens write_fuzz_seeds -- --ignored`.
#[test]
#[ignore = "writes fuzz seeds into the repository"]
fn write_fuzz_seeds() {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../fuzz/corpus");
    let key = signing_key(1);
    let optional = format!(
        "{READ_AND_SUGGEST}\n[[capabilities]]\nname = \"egress:api.example.com\"\npurpose = \"Sends it.\"\noptional = true\n"
    );
    let text = manifest(None, "1.0.0", &optional);
    let mut entries = files(&text, rust_guest());
    entries.push(Entry { name: "icon.png", data: tiny_png(16, 16, Some("note")) });
    let unsigned = package_of(entries, None);
    let signed = signed_hello(&key, "1.0.0", READ_AND_SUGGEST);
    let body = format!(
        "publisher = \"{}\"\nsequence = 1\n\n[[revoked]]\nid = \"com.example.hello\"\nversions = [\"*\"]\nreason = \"malware\"\n",
        public(&key).key_id()
    );
    let seeds: [(&str, Vec<Seed>); 4] = [
        ("lens_tar", vec![("unsigned", unsigned.clone()), ("signed", signed.clone())]),
        ("lens_package", vec![("unsigned", unsigned)]),
        (
            "lens_manifest",
            vec![
                ("full", text.into_bytes()),
                (
                    "signed",
                    manifest(Some(&public(&key).key_id()), "2.0.0-rc.1", READ_AND_SUGGEST)
                        .into_bytes(),
                ),
            ],
        ),
        ("lens_revocation", vec![("list", sign_revocation_list(&key, &body))]),
    ];
    for (target, files) in seeds {
        let dir = root.join(target);
        std::fs::create_dir_all(&dir).expect("corpus dir");
        for (name, bytes) in files {
            std::fs::write(dir.join(format!("seed-{name}")), bytes).expect("seed");
        }
    }
}

// ----------------------------------------------------- TP2-16 additions

/// Through the manager: a flipped byte in `component.wasm` or the manifest
/// is refused and writes nothing; a package from an unknown key is refused
/// until the user trusts that key, then installs and runs.
#[test]
fn the_manager_refuses_flipped_bytes_and_untrusted_keys_until_trusted() {
    let rig = rig_with(None);
    let settings = LensSettings::default();
    let package = signed_hello(&rig.key, "1.0.0", READ_AND_SUGGEST);
    let inspect = |bytes: &[u8]| rig.tokio.block_on(rig.manager.inspect(bytes, &settings)).err();
    assert_eq!(inspect(&package), Some(PackageError::UntrustedPublisher));

    let key = public(&rig.key);
    assert!(rig.tokio.block_on(rig.manager.trust_publisher(&key, "Example", None)).expect("trust"));
    let entries = tar::read(&package).expect("read");
    for target in ["component.wasm", "manifest.toml"] {
        let mut edited = entries.clone();
        let entry = edited.iter_mut().find(|e| e.name == target).expect("entry");
        let at = entry.data.len() / 3;
        entry.data[at] ^= 0x20;
        assert_eq!(
            inspect(&tar::write(&edited).expect("write")),
            Some(PackageError::Signature),
            "{target}"
        );
    }
    assert_eq!(rig.tokio.block_on(rig.db.reader().lenses()).expect("lenses"), []);
    let lens = rig.install(&package, &read_and_suggest()).expect("installs once trusted");
    assert!(rig.runs(lens));
}

/// The run-time half of S18: whatever the database says, an unsigned lens's
/// capabilities never include egress, `read:audio` or `read:people`
/// (`LensManager::load` builds them with the signed flag from the row).
#[test]
fn the_runtime_never_grants_egress_audio_or_people_to_an_unsigned_lens() {
    use crate::GrantedCaps;
    for forbidden in [
        Capability::Egress("api.example.com".to_owned()),
        Capability::ReadAudio,
        Capability::ReadPeople,
    ] {
        let caps = vec![Capability::ReadScreen, forbidden.clone()];
        assert!(GrantedCaps::new(caps.clone(), false).is_err(), "{forbidden}");
        assert!(GrantedCaps::new(caps, true).is_ok(), "{forbidden} is fine when signed");
    }
    assert!(GrantedCaps::new(vec![Capability::ReadScreen, Capability::Storage], false).is_ok());
}
