//! `aftersight export`: a decrypted, unencrypted copy of a time range.
//!
//! The daemon records the export in the audit log first (`POST /v1/export`),
//! and audits each image fetch as usual. Files are created with mode 0600 in a
//! 0700 directory, with `create_new`, so nothing existing is overwritten.
//! `manifest.json` is written last: a directory without it is incomplete.
//!
//! Layout: `manifest.json`, and `frames/<id>.json` with `frames/<id>.jpg`.

use std::fs::{DirBuilder, OpenOptions};
use std::io::Write;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::Path;
use std::time::Duration;

use aftersight_api::{ClientError, LocalClient, Scope, SearchQuery, MAX_LIMIT};
use serde::Serialize;

use crate::auth;
use crate::cli::ExportArgs;
use crate::exit::Failure;
use crate::output::{self, JSON_VERSION};
use crate::time::{format_utc, now_ms};

const WARNING: &str = "warning: the export is NOT encrypted. Anyone who can read the output \
                       directory can read this part of your screen history. Delete it when done.";
const AUDIO_WARNING: &str = "warning: decrypted audio is in this export. Anyone who can read \
                             these files can hear what was said, including secrets that were \
                             scrubbed from the transcript. Delete the folder when done.";
const RETRIES: u32 = 8;
#[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
const PAGE: u32 = MAX_LIMIT as u32;

#[derive(Serialize)]
struct Manifest {
    version: u32,
    encrypted: bool,
    from: i64,
    to: i64,
    exported_at: i64,
    audit_id: i64,
    frames: u64,
    images: u64,
    images_missing: u64,
    transcripts: u64,
    audio: u64,
    audio_missing: u64,
    untrusted: bool,
}

pub async fn run(args: ExportArgs, json: bool) -> Result<(), Failure> {
    if args.from > args.to {
        return Err(Failure::usage("--from is after --to"));
    }
    let client = auth::client(Scope::Admin).await?;
    prepare_dir(&args.out)?;
    let frames_dir = args.out.join("frames");
    DirBuilder::new()
        .mode(0o700)
        .create(&frames_dir)
        .map_err(|_| Failure::error("the frames directory could not be created"))?;
    eprintln!("{WARNING}");
    if args.include_audio {
        eprintln!("{AUDIO_WARNING}");
    }
    let started = retry(|| client.start_export(args.from, args.to, args.include_audio)).await?;
    let mut manifest = Manifest {
        version: JSON_VERSION,
        encrypted: false,
        from: args.from,
        to: args.to,
        exported_at: now_ms(),
        audit_id: started.audit_id,
        frames: 0,
        images: 0,
        images_missing: 0,
        transcripts: 0,
        audio: 0,
        audio_missing: 0,
        untrusted: true,
    };
    copy_frames(&client, &args, &frames_dir, &mut manifest).await?;
    copy_transcripts(&client, &args, &mut manifest).await?;
    let bytes = serde_json::to_vec_pretty(&manifest)
        .map_err(|_| Failure::error("the manifest could not be encoded"))?;
    write_private(&args.out.join("manifest.json"), &bytes)?;
    if json {
        return output::json(&output::Export {
            version: JSON_VERSION,
            out: args.out.display().to_string(),
            encrypted: false,
            audit_id: manifest.audit_id,
            frames: manifest.frames,
            images: manifest.images,
            images_missing: manifest.images_missing,
            transcripts: manifest.transcripts,
            audio: manifest.audio,
            audio_missing: manifest.audio_missing,
        });
    }
    println!(
        "Exported {} frame(s), {} image(s), and {} transcript(s) from {} to {} into {}.",
        manifest.frames,
        manifest.images,
        manifest.transcripts,
        format_utc(args.from),
        format_utc(args.to),
        args.out.display()
    );
    if manifest.images_missing > 0 {
        println!("{} frame(s) had no stored image.", manifest.images_missing);
    }
    println!("The files are unencrypted (mode 0600). Audit row {}.", manifest.audit_id);
    Ok(())
}

async fn copy_frames(
    client: &LocalClient,
    args: &ExportArgs,
    dir: &Path,
    manifest: &mut Manifest,
) -> Result<(), Failure> {
    let mut cursor = None;
    loop {
        let query = SearchQuery {
            q: String::new(),
            from: Some(args.from),
            to: Some(args.to),
            app: None,
            limit: PAGE,
            cursor: cursor.take(),
            mode: None,
            sources: None,
            speaker: None,
        };
        let page = retry(|| client.timeline(&query)).await?;
        for hit in &page.hits {
            let id = hit.frame_id;
            let frame = retry(|| client.frame(id)).await?;
            let bytes = serde_json::to_vec_pretty(&frame)
                .map_err(|_| Failure::error("a frame could not be encoded"))?;
            write_private(&dir.join(format!("{id}.json")), &bytes)?;
            manifest.frames += 1;
            match retry(|| client.frame_image(id)).await {
                Ok(jpeg) => {
                    write_private(&dir.join(format!("{id}.jpg")), &jpeg)?;
                    manifest.images += 1;
                }
                Err(failure) if failure.code.as_deref() == Some("AS-API-404") => {
                    manifest.images_missing += 1
                }
                Err(failure) => return Err(failure),
            }
        }
        match page.next {
            Some(next) => cursor = Some(next),
            None => return Ok(()),
        }
    }
}

/// Scrubbed transcript text as JSON and plain text. Audio is optional Ogg/Opus.
/// Embeddings are not a field on these responses and are not written.
async fn copy_transcripts(
    client: &LocalClient,
    args: &ExportArgs,
    manifest: &mut Manifest,
) -> Result<(), Failure> {
    let mut cursor = None;
    let mut dir: Option<std::path::PathBuf> = None;
    loop {
        let page = retry(|| {
            client.transcripts("", Some(args.from), Some(args.to), None, PAGE, cursor.as_deref())
        })
        .await?;
        for hit in page.hits {
            let transcripts = match &dir {
                Some(path) => path.clone(),
                None => {
                    let path = args.out.join("transcripts");
                    DirBuilder::new().mode(0o700).create(&path).map_err(|_| {
                        Failure::error("the transcripts directory could not be created")
                    })?;
                    dir = Some(path.clone());
                    path
                }
            };
            let body = serde_json::json!({
                "untrusted": true,
                "id": hit.id,
                "start_ts": hit.start_ts,
                "end_ts": hit.end_ts,
                "meeting": hit.meeting,
                "text": hit.snippet,
                "speaker": hit.speaker.as_ref().map(|speaker| speaker.label.clone()),
            });
            let bytes = serde_json::to_vec_pretty(&body)
                .map_err(|_| Failure::error("a transcript could not be encoded"))?;
            write_private(&transcripts.join(format!("{}.json", hit.id)), &bytes)?;
            write_private(
                transcripts.join(format!("{}.txt", hit.id)).as_path(),
                hit.snippet.as_bytes(),
            )?;
            manifest.transcripts += 1;
            if args.include_audio {
                if let Some(chunk) = hit.chunk {
                    match retry(|| client.audio_chunk(chunk)).await {
                        Ok(ogg) => {
                            let audio = args.out.join("audio");
                            if !audio.exists() {
                                DirBuilder::new().mode(0o700).create(&audio).map_err(|_| {
                                    Failure::error("the audio directory could not be created")
                                })?;
                            }
                            write_private(&audio.join(format!("{chunk}.ogg")), &ogg)?;
                            manifest.audio += 1;
                        }
                        Err(failure) if failure.code.as_deref() == Some("AS-API-404") => {
                            manifest.audio_missing += 1;
                        }
                        Err(failure) => return Err(failure),
                    }
                }
            }
        }
        match page.next {
            Some(next) => cursor = Some(next),
            None => return Ok(()),
        }
    }
}

/// Retries 429 with a short backoff. Image fetches are rate limited per token.
async fn retry<T, F, Fut>(mut call: F) -> Result<T, Failure>
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = Result<T, ClientError>>,
{
    let mut attempt = 0;
    loop {
        match call().await {
            Err(ClientError::Api { status: 429, .. }) if attempt < RETRIES => {
                attempt += 1;
                tokio::time::sleep(Duration::from_millis(250 * u64::from(attempt))).await;
            }
            other => return other.map_err(Failure::from),
        }
    }
}

/// Creates `dir` with mode 0700, or accepts an empty directory we own and sets it to 0700.
fn prepare_dir(dir: &Path) -> Result<(), Failure> {
    match std::fs::symlink_metadata(dir) {
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            DirBuilder::new().mode(0o700).create(dir).map_err(|_| {
                Failure::error("the output directory could not be created")
                    .with_fix("Check that its parent exists and is writable.")
            })
        }
        Err(_) => Err(Failure::error("the output directory could not be read")),
        Ok(meta) => {
            if !meta.is_dir() || meta.uid() != aftersight_api::current_uid() {
                return Err(Failure::usage(
                    "--out must be a new directory, or an empty directory you own",
                ));
            }
            let empty = std::fs::read_dir(dir)
                .map_err(|_| Failure::error("the output directory could not be read"))?
                .next()
                .is_none();
            if !empty {
                return Err(Failure::usage("--out is not empty; export never overwrites files"));
            }
            std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))
                .map_err(|_| Failure::error("the output directory mode could not be set to 0700"))
        }
    }
}

/// Mode 0600 from creation, and never over an existing file.
fn write_private(path: &Path, bytes: &[u8]) -> Result<(), Failure> {
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)
        .map_err(|_| Failure::error("an export file could not be created"))?;
    file.write_all(bytes)
        .and_then(|()| file.sync_all())
        .map_err(|_| Failure::error("an export file could not be written"))
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::PermissionsExt;

    use super::{prepare_dir, write_private};

    #[test]
    fn files_are_0600_in_a_0700_directory_and_never_overwritten() {
        let root = tempfile::tempdir().expect("temp");
        let out = root.path().join("export");
        prepare_dir(&out).expect("create");
        let mode = |path: &std::path::Path| {
            std::fs::metadata(path).expect("meta").permissions().mode() & 0o777
        };
        assert_eq!(mode(&out), 0o700);
        let file = out.join("a.json");
        write_private(&file, b"{}").expect("write");
        assert_eq!(mode(&file), 0o600);
        assert!(write_private(&file, b"[]").is_err(), "an existing file was overwritten");
        assert_eq!(std::fs::read(&file).expect("read"), b"{}");
        assert!(prepare_dir(&out).is_err(), "a non-empty directory was accepted");
        let empty = root.path().join("empty");
        std::fs::create_dir(&empty).expect("mkdir");
        std::fs::set_permissions(&empty, std::fs::Permissions::from_mode(0o755)).expect("chmod");
        prepare_dir(&empty).expect("empty dir");
        assert_eq!(mode(&empty), 0o700);
        assert!(prepare_dir(&file).is_err(), "a file was accepted as --out");
    }
}
