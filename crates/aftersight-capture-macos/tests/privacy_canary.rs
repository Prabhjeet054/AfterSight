//! Fifteen minutes of real capture, then a search for planted TextEdit secrets.
//!
//! `cargo test` starts this binary and returns without grabbing. Set
//! `AFTERSIGHT_PRIVACY_CANARY=1` to record. `AFTERSIGHT_CANARY_SECS` overrides
//! the 900 second run. The note file is outside the database directory.

// `harness = false`: this file is the binary, so it needs a `main` on every
// target. It drives the real macOS frameworks; elsewhere there is nothing to run.
#[cfg(not(target_os = "macos"))]
fn main() {}

#[cfg(target_os = "macos")]
fn main() {
    canary::main();
}

#[cfg(target_os = "macos")]
mod canary {
    use std::fs;
    use std::path::{Path, PathBuf};
    use std::process::Command;
    use std::sync::Arc;
    use std::time::{Duration, SystemTime, UNIX_EPOCH};

    pub(super) fn main() {
        if std::env::var("AFTERSIGHT_PRIVACY_CANARY").ok().as_deref() != Some("1") {
            return;
        }
        if let Err(err) = run() {
            eprintln!("privacy_canary error: {err}");
            std::process::exit(1);
        }
    }

    fn run() -> Result<(), String> {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .map_err(|err| err.to_string())?;
        runtime.block_on(live())
    }

    async fn live() -> Result<(), String> {
        use aftersight_capture::{
            DbMediaSealer, DbWriterSink, Pipeline, PipelineConfig, PipelineParts, Trigger,
            TriggerKind, TriggerSource,
        };
        use aftersight_capture_macos::{
            accessibility_trusted, preflight_screen_recording, MacOcrEngine, MacScreenSource,
            MacTextSource, MacTriggerSource, ScreenOptions,
        };
        use aftersight_config::Settings;
        use aftersight_core::{Metrics, SystemClock};
        use aftersight_crypto::{derive_key, KeyClass, MasterKey};
        use aftersight_db::{CaptureDb, NopMediaCleanup, WriterSecrets};
        use futures_core::Stream;

        let screen_ok = preflight_screen_recording();
        let ax_ok = accessibility_trusted();
        println!("screen_recording={screen_ok} accessibility={ax_ok}");
        if !screen_ok {
            return Err("Screen Recording is off for this process. Capture was not started.".into());
        }

        let seconds = std::env::var("AFTERSIGHT_CANARY_SECS")
            .ok()
            .and_then(|value| value.parse::<u64>().ok())
            .unwrap_or(900);
        let secrets = planted();
        let note = std::env::temp_dir()
            .join(format!("aftersight-canary-notes-{}.txt", std::process::id()));
        fs::write(&note, note_body(&secrets)).map_err(|err| err.to_string())?;
        let _ = Command::new("osascript")
        .args([
            "-e",
            "tell application \"TextEdit\" to close (every document whose name contains \"aftersight-canary\") saving no",
        ])
        .status();
        let status = Command::new("open").args(["-a", "TextEdit"]).arg(&note).status();
        println!("textedit_open={status:?} note={}", note.display());
        let _ = Command::new("osascript")
            .args([
                "-e",
                "tell application \"TextEdit\" to set size of text of front document to 28",
            ])
            .status();
        tokio::time::sleep(Duration::from_secs(2)).await;

        let root =
            std::env::temp_dir().join(format!("aftersight-privacy-canary-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).map_err(|err| err.to_string())?;
        let media = root.join("media");
        fs::create_dir(&media).map_err(|err| err.to_string())?;
        let master = MasterKey::generate().map_err(|err| err.to_string())?;
        let db = CaptureDb::open(
            &root,
            &derive_key(&master, KeyClass::Db, b"").expect("phase 0 key class"),
            WriterSecrets {
                media_root: derive_key(&master, KeyClass::MediaRoot, b"")
                    .expect("phase 0 key class"),
                audio_root: derive_key(&master, KeyClass::AudioRoot, b"")
                    .expect("phase 0 key class"),
                audit_key: derive_key(&master, KeyClass::Audit, b"").expect("phase 0 key class"),
            },
            Arc::new(NopMediaCleanup),
            "0.1.0-canary",
            &SystemClock,
            Arc::new(Metrics::new()),
            2,
        )
        .map_err(|err| err.to_string())?;

        let settings = Settings::defaults();
        let screen_options = ScreenOptions {
            excluded_bundles: settings.privacy.excluded_bundle_ids.clone(),
            max_frame_dimension: settings.capture.max_frame_dimension,
            ..ScreenOptions::default()
        };
        let mac = Arc::new(MacTriggerSource::start(Duration::from_secs(u64::from(
            settings.capture.idle_capture_interval_secs,
        ))));
        let pipeline = Pipeline::start(PipelineParts {
            screen: Arc::new(MacScreenSource::new(screen_options)),
            text: Arc::new(MacTextSource::start()),
            ocr: Arc::new(MacOcrEngine::new()),
            system: mac.clone(),
            sink: Arc::new(DbWriterSink::new(db.writer().clone())),
            sealer: Arc::new(DbMediaSealer::new(db.writer().clone(), &media)),
            config: PipelineConfig::from_settings(&settings),
            metrics: Arc::new(Metrics::new()),
        });
        pipeline.push(Trigger::all(TriggerKind::WindowFocus, now_ms()));

        let end = tokio::time::Instant::now() + Duration::from_secs(seconds);
        let mut stream = std::pin::pin!(mac.triggers());
        println!("recording_secs={seconds}");
        loop {
            if tokio::time::Instant::now() >= end {
                break;
            }
            tokio::select! {
                item = std::future::poll_fn(|cx| stream.as_mut().poll_next(cx)) => {
                    match item {
                        Some(trigger) => pipeline.push(trigger),
                        None => break,
                    }
                }
                () = tokio::time::sleep_until(end) => break,
            }
        }
        tokio::time::sleep(Duration::from_millis(800)).await;
        pipeline.settled().await;
        let stats = pipeline.stats();
        println!(
            "persisted={} skipped={} dropped={}",
            stats.persisted,
            stats.skipped_total(),
            stats.dropped_total()
        );

        let rows = frame_text(&db).await.map_err(|err| err.to_string())?;
        let mut text_leaks = Vec::new();
        for secret in &secrets {
            let hit = rows.iter().any(|row| {
                row.text.contains(&secret.value)
                    || row.title.as_deref().is_some_and(|title| title.contains(&secret.value))
                    || row.url.as_deref().is_some_and(|url| url.contains(&secret.value))
            });
            println!("text {} {}", secret.label, if hit { "LEAKED" } else { "absent" });
            if hit {
                text_leaks.push(secret.label);
            }
        }
        let mut raw_leaks = Vec::new();
        for secret in &secrets {
            let hits = files_containing(&root, &secret.value);
            if !hits.is_empty() {
                println!("raw {} files={}", secret.label, hits.len());
                raw_leaks.push(secret.label);
            }
        }
        println!(
            "frames={} text_leaks={} raw_leaks={}",
            rows.len(),
            text_leaks.len(),
            raw_leaks.len()
        );
        if !text_leaks.is_empty() {
            println!("leaked_labels={}", text_leaks.join(","));
        }
        drop(pipeline);
        drop(db);
        let _ = fs::remove_dir_all(&root);
        if !text_leaks.is_empty() || !raw_leaks.is_empty() {
            return Err(format!("leaks text={text_leaks:?} raw={raw_leaks:?}"));
        }
        let _ = fs::remove_file(&note);
        Ok(())
    }

    struct Secret {
        label: &'static str,
        value: String,
    }

    fn planted() -> Vec<Secret> {
        let mut github = String::from("gh");
        github.push('p');
        github.push('_');
        github.push_str(&"a".repeat(20));
        let mut gcp = String::from("AI");
        gcp.push_str("za");
        gcp.push_str(&"B".repeat(35));
        let mut aws = String::new();
        aws.extend(['A', 'K', 'I', 'A']);
        aws.push_str("IOSFODNN7EXAMPLE");
        vec![
            Secret { label: "stripe", value: format!("{}_{}_{}", "sk", "live", "canarykey1") },
            Secret { label: "pem", value: fake_pem() },
            Secret { label: "card", value: "4242 4242 4242 4242".to_owned() },
            Secret { label: "seed", value: "abandon ".repeat(11) + "about" },
            Secret { label: "aws", value: aws },
            Secret { label: "github", value: github },
            Secret { label: "gcp", value: gcp },
            Secret {
                label: "jwt",
                value: format!(
                    "eyJ{}.{}.{}",
                    "hbGciOiJIUzI1NiJ9", "eyJzdWIiOiIxIn0", "dBjftJeZ4CVP00"
                ),
            },
            Secret { label: "ssn", value: "219-09-9999".to_owned() },
            Secret {
                label: "connection",
                value: "postgres://canary:s3cret@localhost/db".to_owned(),
            },
        ]
    }

    fn fake_pem() -> String {
        let begin = format!("-----{} {}-----", "BEGIN", "PRIVATE KEY");
        let end = format!("-----{} {}-----", "END", "PRIVATE KEY");
        format!("{begin}\nMIIB\n{end}")
    }

    fn note_body(secrets: &[Secret]) -> String {
        let mut body = String::from("Aftersight canary\n\n");
        for secret in secrets {
            // The label is hyphenated so a BIP-39 word such as "seed" cannot
            // lengthen the phrase into something other than 12 or 24 words.
            body.push_str("----\n");
            body.push_str("marker-");
            body.push_str(secret.label);
            body.push_str("\n----\n");
            body.push_str(&secret.value);
            body.push_str("\n----\n\n");
        }
        body
    }

    fn now_ms() -> i64 {
        i64::try_from(
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|duration| duration.as_millis())
                .unwrap_or(0),
        )
        .unwrap_or(i64::MAX)
    }

    struct Row {
        text: String,
        title: Option<String>,
        url: Option<String>,
    }

    async fn frame_text(db: &aftersight_db::CaptureDb) -> Result<Vec<Row>, aftersight_db::DbError> {
        use aftersight_db::DbError;
        db.reader()
            .read(|conn| {
                let mut stmt = conn
                    .prepare(
                        "SELECT frame_text.text, frames.window_title, frames.url
                     FROM frames
                     JOIN frame_text ON frame_text.frame_id = frames.id",
                    )
                    .map_err(|_| DbError::Operation)?;
                let mut rows = stmt.query([]).map_err(|_| DbError::Operation)?;
                let mut out = Vec::new();
                while let Some(row) = rows.next().map_err(|_| DbError::Operation)? {
                    out.push(Row {
                        text: row.get(0).map_err(|_| DbError::Operation)?,
                        title: row.get(1).map_err(|_| DbError::Operation)?,
                        url: row.get(2).map_err(|_| DbError::Operation)?,
                    });
                }
                Ok(out)
            })
            .await
    }

    fn files_containing(root: &Path, needle: &str) -> Vec<PathBuf> {
        let bytes = needle.as_bytes();
        let mut found = Vec::new();
        let mut stack = vec![root.to_path_buf()];
        while let Some(dir) = stack.pop() {
            let Ok(entries) = fs::read_dir(&dir) else {
                continue;
            };
            for entry in entries.flatten() {
                let path = entry.path();
                let Ok(meta) = fs::symlink_metadata(&path) else {
                    continue;
                };
                if meta.file_type().is_symlink() {
                    continue;
                }
                if meta.is_dir() {
                    stack.push(path);
                    continue;
                }
                if !meta.is_file() {
                    continue;
                }
                let Ok(data) = fs::read(&path) else {
                    continue;
                };
                if !bytes.is_empty() && data.windows(bytes.len()).any(|window| window == bytes) {
                    found.push(path);
                }
            }
        }
        found
    }
}
