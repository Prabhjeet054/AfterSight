# Lens packages

This is the run sheet and report for Testing 16, lens packaging and install (P2-16). The design and what was built are in [ADR 0051 "As built (P2-16)"](../adr/0051-lens-signing-and-capabilities.md#as-built-p2-16).

**Status, 2026-12-30:**
- **macOS (Apple silicon): items 1–7 pass**, except the parts of 2 that need a UI or daemon that does not exist yet (below).
- **Linux (Fedora 45, aarch64 VM): items 1–6 pass**, run with `cargo test --test-threads=1` (58 lens tests, 13 DB lens tests). Fuzzing ran on macOS only.
- **Windows: not run.** The lens and DB crates and their tests type-check for `x86_64-pc-windows-msvc`.

**Fixtures.** Packages are built in the tests with the crate's own deterministic tar writer and signed with Ed25519 test keys made from fixed bytes (never a real publisher key). The component is the TP2-15 Rust guest, or a WAT component where a specific import is needed. The manager runs against the real encrypted capture database, the real lens root key and the real encrypted package store. "First-party" means a test key passed to the manager as the compiled-in key, because the repository's `lenses/first-party.pub` is still the maintainer placeholder `unset`.

Tests: `crates/aftersight-lens/src/package_tests.rs` (P) and `crates/aftersight-db/src/lens_tests.rs` (D).

| # | Item | Tests | Result |
|---|---|---|---|
| 1 | First-party package installs; a flipped byte in `component.wasm` or the manifest is refused; an untrusted key is refused until trusted | P `the_first_party_key_is_recorded_as_builtin_and_cannot_be_removed`, `the_manager_refuses_flipped_bytes_and_untrusted_keys_until_trusted`, `any_flipped_byte_in_a_signed_entry_is_refused`, `only_trusted_keys_verify_and_the_manifest_must_name_the_signer` | Pass. A flip in any entry, including README and the signature, or an added entry, gives `signature` and writes nothing. |
| 2 | Unsigned: refused with `allow_unsigned = false`; installs with `true` but never gets egress, `read:audio` or `read:people` | P `unsigned_lenses_install_only_when_allowed_and_never_get_egress_audio_or_people`, `unsigned_packages_need_the_setting_and_name_no_publisher`, `the_runtime_never_grants_egress_audio_or_people_to_an_unsigned_lens` | Pass for the install path and the run-time path: a required forbidden capability makes the package uninstallable, an optional one is marked not grantable in the consent plan and refused if ticked, and `GrantedCaps` refuses all three for an unsigned lens whatever the row says. **Not tested:** the consent UI (P2-27) and the daemon/API (P2-17, P2-24), which do not exist yet. The UI is to render `ConsentItem.grantable`; the daemon is to load through `LensManager::load`, which is what the run-time test covers. |
| 3 | A manifest without egress whose component imports the egress interface is refused | P `a_package_whose_component_imports_egress_without_the_capability_is_refused`, `a_component_may_import_only_what_its_capabilities_cover` | Pass: `imports_exceed_capabilities`, no row written. The same holds for `query`, `storage` and `suggest`. |
| 4 | Update adding `egress:api.example.com` needs re-consent, and the old version runs until then; a downgrade is refused | P `updates_need_the_same_key_a_newer_version_and_reconsent_for_new_hosts` | Pass. Without consent, `update` refuses and the installed 1.1.0 still loads and runs; with consent, 1.2.0 replaces it and a second apply is `stale`. A lower or equal version is `downgrade`; another publisher's key is `publisher_changed`. |
| 5 | A revocation list quarantines the lens on the next check | P `a_signed_revocation_list_quarantines_the_lens_with_a_reason` | Pass: `quarantined`, reason `revoked:malware`; the lens loads as quarantined and does not run. A list signed by another key is refused, a replayed sequence is `stale`, enabling does not lift the quarantine, and the fetcher is called only when the check runs. |
| 6 | Uninstall: `lens_storage` rows gone, lens key gone, a raw grep of DB and WAL finds no canary the lens stored after the checkpoint | D `uninstall_leaves_no_canary_in_the_encrypted_database_or_wal`, `uninstall_leaves_no_canary_bytes_in_an_unencrypted_copy_of_the_schema`; P `uninstall_shreds_the_key_and_deletes_files_storage_and_suggestions` | Pass. See below. |
| 7 | Fuzz the manifest parser and the tar reader 10 minutes each with zero crashes; `../`, absolute paths and symlinks refused | `cargo +nightly fuzz run lens_manifest` / `lens_tar` with `-max_total_time=600`; P `tar_entries_with_paths_links_or_extensions_are_refused` | Pass: manifest 1,581,919 runs, tar 1,642,690 runs, no crash, no artifact. The tar target also asserts that any accepted archive rewrites byte for byte. |

**Item 6 in detail.** The lens's key is not kept as a NULL column: uninstall sets `wrapped_key` to NULL and then deletes the `lenses` row in the same transaction, so both the row and the key are gone. The capture database is SQLCipher-encrypted, so a raw grep of it finds nothing even before uninstall; the first test shows that (the 40 canary values are readable through SQL, absent from the raw database and WAL, before and after). That alone proves nothing about deletion, so, as in the forget tests (`audio_read_tests`, `index_tests`), the second test runs the same production `uninstall_lens` and checkpoint on an unencrypted database with the same schema and pragmas (`secure_delete = ON`, WAL). There a raw grep finds the stored canary, the canary in the lens's suggestion and the wrapped-key bytes before uninstall, and none of them after. With `secure_delete` turned off as a mutation, the stored and suggestion canaries survive and the test fails.

Lenses cannot write `lens_storage` through the database yet (the storage service is P2-17), so the canary rows are inserted with SQL in the shape that service will write. Values will also be encrypted under the per-lens key then, which this test does not rely on.

**Mutation checks** (each applied alone, then reverted):

| Mutation | Caught by |
|---|---|
| An update never needs re-consent | `updates_need_the_same_key_…` |
| The same version counts as an update | `updates_need_the_same_key_…` |
| The `egress` import needs no capability | `a_component_may_import_only_what_…` |
| `secure_delete` off | `uninstall_leaves_no_canary_bytes_…` |
| Control bytes allowed in tar names | Not caught: such a name is still not one of the five allowed entries and is refused as `unknown_entry`. The check is a second layer. |

**Gates run:** clippy `-D warnings` on the lens and DB crates, fmt, the lens and DB suites (the one failure seen was `insert_p99_during_a_hundred_thousand_audio_rows` while both fuzzers were running; it passes alone, as at TP2-15).
