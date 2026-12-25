//! `status`, `pause`, `resume`, `forget`, `search`, `token`, and `mcp`.

use aftersight_api::{ForgetLast, ForgetRange, ForgetRequest, Scope, SearchQuery};

use crate::auth;
use crate::cli::{ForgetArgs, SearchArgs, TokenAction};
use crate::exit::Failure;
use crate::output::{self, JSON_VERSION};
use crate::term::{clean, confirm};
use crate::time::{format_age, format_utc, now_ms};

pub async fn status(json: bool) -> Result<(), Failure> {
    let health = auth::client(Scope::Read).await?.health().await?;
    let now = now_ms();
    let status = output::Status {
        version: JSON_VERSION,
        state: health.state.as_str(),
        healthy: health.healthy,
        reasons: health.reasons.iter().map(|reason| reason.as_str()).collect(),
        db_ok: health.db_ok,
        last_frame_at: health.last_frame_persisted_at,
        last_frame_age_ms: health.last_frame_persisted_at.map(|ts| (now - ts).max(0)),
        disk_free_bytes: health.disk_free_bytes,
        screen_recording: health.permissions.screen_recording,
        accessibility: health.permissions.accessibility,
        recovery: health.recovery,
        paused: health.pause.paused,
        metrics: health.metrics,
        pipeline: health.pipeline,
        index: health.index,
        audio: health.audio,
        llm: health.llm,
        components_healthy: health.components_healthy,
        platform: health.platform,
    };
    if json {
        return output::json(&status);
    }
    let verdict = if status.healthy { "healthy" } else { "not healthy" };
    println!("Aftersight is {} ({verdict})", status.state);
    let reasons =
        if status.reasons.is_empty() { "none".to_owned() } else { status.reasons.join(", ") };
    println!("  reasons:      {reasons}");
    match (status.last_frame_at, status.last_frame_age_ms) {
        (Some(ts), Some(age)) => {
            println!("  last frame:   {} ({} ago)", format_utc(ts), format_age(age))
        }
        _ => println!("  last frame:   none yet"),
    }
    match status.disk_free_bytes {
        Some(bytes) => println!("  disk free:    {}", format_bytes(bytes)),
        None => println!("  disk free:    unknown"),
    }
    println!("  database:     {}", if status.db_ok { "ok" } else { "faulted" });
    if let Some(platform) = &status.platform {
        let backend = platform.capture_backend.as_deref().unwrap_or("none");
        println!("  capture:      {backend} on {}", platform.os);
        for notice in &platform.notices {
            println!("  notice:       {notice}");
        }
    }
    println!(
        "  permissions:  screen recording {}, accessibility {}",
        granted(status.screen_recording),
        granted(status.accessibility)
    );
    if let Some(index) = &status.index {
        let state = if index.running { "" } else { ", not running" };
        let capped = if index.capped > 0 {
            format!(", {} oldest dropped by the cap of {}", index.capped, index.max_vectors)
        } else {
            String::new()
        };
        println!(
            "  semantic:     {} of {} chunks indexed{capped}{state}",
            index.indexed, index.total
        );
    }
    if let Some(audio) = &status.audio {
        let reasons = if audio.reasons.is_empty() {
            String::new()
        } else {
            format!(" ({})", clean(&audio.reasons.join(", "), 128))
        };
        let lag = audio
            .transcribe_lag_ms
            .map_or_else(String::new, |lag| format!(", oldest {} behind", format_age(lag)));
        println!(
            "  audio:        {}{reasons}, {} mode, {} waiting for transcription{lag}",
            clean(&audio.state, 32),
            clean(&audio.mode, 32),
            audio.transcribe_backlog
        );
    }
    if let Some(llm) = &status.llm {
        let reason =
            llm.reason.as_deref().map_or_else(String::new, |r| format!(" ({})", clean(r, 32)));
        println!("  local LLM:    {}{reason}", clean(&llm.state, 32));
    }
    if let Some(recovery) = &status.recovery {
        println!("  recovery:     {}", clean(recovery, 128));
    }
    Ok(())
}

pub async fn reindex(json: bool) -> Result<(), Failure> {
    let done = auth::client(Scope::Control).await?.reindex().await?;
    if json {
        return output::json(&output::Reindex {
            version: JSON_VERSION,
            chunks_removed: done.chunks_removed,
            rebuilding: done.rebuilding,
        });
    }
    println!("Dropped {} chunks and their vectors.", done.chunks_removed);
    if done.rebuilding {
        println!("The index is rebuilding in the background; `aftersight status` shows progress.");
    } else {
        println!("Semantic search is off or its model is not installed; nothing rebuilds now.");
    }
    Ok(())
}

fn granted(yes: bool) -> &'static str {
    if yes {
        "granted"
    } else {
        "missing"
    }
}

#[allow(clippy::cast_precision_loss)]
fn format_bytes(bytes: u64) -> String {
    const GIB: f64 = 1024.0 * 1024.0 * 1024.0;
    const MIB: f64 = 1024.0 * 1024.0;
    let value = bytes as f64;
    if value >= GIB {
        format!("{:.1} GiB", value / GIB)
    } else {
        format!("{:.0} MiB", value / MIB)
    }
}

pub async fn pause(minutes: Option<u32>, json: bool) -> Result<(), Failure> {
    let state = auth::client(Scope::Control).await?.pause(minutes).await?;
    print_pause(&state, json)
}

pub async fn resume(json: bool) -> Result<(), Failure> {
    let state = auth::client(Scope::Control).await?.resume().await?;
    print_pause(&state, json)
}

fn print_pause(state: &aftersight_api::PauseState, json: bool) -> Result<(), Failure> {
    if json {
        return output::json(&output::Pause {
            version: JSON_VERSION,
            paused: state.paused,
            until: state.until,
        });
    }
    match (state.paused, state.until) {
        (true, Some(until)) => println!("Capture is paused until {}.", format_utc(until)),
        (true, None) => println!("Capture is paused until you run `aftersight resume`."),
        (false, _) => println!("Capture is running."),
    }
    Ok(())
}

pub async fn forget(args: ForgetArgs, json: bool) -> Result<(), Failure> {
    let (request, window) = match (args.last, args.from, args.to) {
        (Some(minutes), _, _) => (
            ForgetRequest::Last(ForgetLast { last_minutes: minutes, delete_cited_chats: None }),
            format!("the last {minutes} minute{}", if minutes == 1 { "" } else { "s" }),
        ),
        (None, Some(from), Some(to)) => {
            if from > to {
                return Err(Failure::usage("--from is after --to"));
            }
            (
                ForgetRequest::Range(ForgetRange { from, to, delete_cited_chats: None }),
                format!("{} to {}", format_utc(from), format_utc(to)),
            )
        }
        _ => return Err(Failure::usage("give --last, or --from and --to")),
    };
    let client = auth::client(Scope::Control).await?;
    if !args.yes {
        let question = format!(
            "This permanently deletes every frame from {window}, with its text and image. It cannot be undone."
        );
        if !confirm(&question, "forget")? {
            return Err(Failure::error("cancelled; nothing was deleted"));
        }
    }
    let forgotten = client.forget(&request).await?;
    if json {
        return output::json(&output::Forget {
            version: JSON_VERSION,
            frames_removed: forgotten.frames_removed,
        });
    }
    println!("Deleted {} frame(s) from {window}.", forgotten.frames_removed);
    Ok(())
}

pub async fn search(args: SearchArgs, json: bool) -> Result<(), Failure> {
    if args.query.trim().is_empty() {
        return Err(Failure::usage("the search query is empty"));
    }
    let query = SearchQuery {
        q: args.query,
        from: args.since.map(|since| now_ms() - since),
        to: None,
        app: args.app,
        limit: args.limit,
        cursor: args.cursor,
        mode: args.mode.clone(),
        sources: args.sources.clone(),
        speaker: None,
    };
    let audio = args
        .sources
        .as_deref()
        .is_some_and(|sources| sources.split(',').any(|part| part.trim() == "audio"));
    let scope = if audio { Scope::Admin } else { Scope::Read };
    let page = auth::client(scope).await?.search(&query).await?;
    let hits: Vec<output::Hit> = page
        .hits
        .into_iter()
        .map(|hit| output::Hit {
            frame_id: hit.frame_id,
            ts: hit.ts,
            app: hit.app,
            window_title: hit.window_title,
            snippet: hit.snippet,
        })
        .collect();
    if json {
        return output::json(&output::Search {
            version: JSON_VERSION,
            untrusted: true,
            hits,
            next: page.next,
            mode: page.mode,
            degraded: page.degraded,
            transcripts: page.transcripts.map(|hits| {
                hits.into_iter()
                    .map(|hit| output::TranscriptHit {
                        id: hit.id,
                        start_ts: hit.start_ts,
                        meeting: hit.meeting,
                        speaker: hit.speaker.map(|speaker| speaker.label),
                        snippet: hit.snippet,
                    })
                    .collect()
            }),
        });
    }
    if let Some(mode) = &page.mode {
        println!("mode: {mode}");
    }
    if let Some(degraded) = &page.degraded {
        println!("degraded: {degraded}");
    }
    let transcripts = page.transcripts.as_deref().unwrap_or(&[]);
    if hits.is_empty() && transcripts.is_empty() {
        println!("No matches.");
        return Ok(());
    }
    for hit in &hits {
        let title = hit
            .window_title
            .as_deref()
            .map(|title| format!(" — {}", clean(title, 80)))
            .unwrap_or_default();
        println!("{}  #{}  {}{title}", format_utc(hit.ts), hit.frame_id, clean(&hit.app, 40));
        println!("    {}", clean(&hit.snippet, 200));
    }
    for hit in transcripts {
        let speaker = hit
            .speaker
            .as_ref()
            .map_or_else(|| "unknown".to_owned(), |speaker| clean(&speaker.label, 64));
        println!("transcript {}  {}  {speaker}", hit.id, format_utc(hit.start_ts));
        println!("    {}", clean(&hit.snippet, 200));
    }
    if let Some(next) = &page.next {
        println!("More results: add --cursor {}", clean(next, 600));
    }
    Ok(())
}

pub async fn token(action: TokenAction, json: bool) -> Result<(), Failure> {
    match action {
        TokenAction::Create { name, scope } => create_token(&name, &scope, json).await,
        TokenAction::List => list_tokens(json).await,
        TokenAction::Revoke { id } => {
            let revoked = auth::client(Scope::Admin).await?.revoke_token(id).await?;
            if json {
                return output::json(&output::Revoked {
                    version: JSON_VERSION,
                    id,
                    revoked: revoked.revoked,
                });
            }
            println!("Token {id} is revoked.");
            Ok(())
        }
    }
}

/// With `AFTERSIGHT_TOKEN` the request carries that bearer. Without it, the
/// daemon's same-uid bootstrap applies: no bearer, Unix socket only.
async fn create_token(name: &str, scope: &str, json: bool) -> Result<(), Failure> {
    if !(1..=aftersight_api::MAX_TOKEN_NAME).contains(&name.len())
        || name.chars().any(char::is_control)
    {
        return Err(Failure::usage("--name must be 1 to 64 characters with no control characters"));
    }
    let scope = aftersight_api::Grant::parse(scope).ok_or_else(|| {
        Failure::usage(
            "--scope must be admin, or scopes joined by commas in the order read, read_audio, chat, control (such as read,read_audio)",
        )
    })?;
    let base = auth::anonymous()?;
    let client = match auth::env_token()? {
        Some(token) => base.with_token(token),
        None => base,
    };
    let created = client.create_token(name, scope).await?;
    if json {
        return output::json(&output::CreatedToken {
            version: JSON_VERSION,
            id: created.id,
            name: created.name,
            scope: created.scope.as_string(),
            token: created.token,
        });
    }
    // The bearer alone on stdout, once, so it can be piped into a secret store.
    println!("{}", created.token);
    eprintln!("Token {} ({}) created. It is shown once; store it now.", created.id, created.scope);
    Ok(())
}

async fn list_tokens(json: bool) -> Result<(), Failure> {
    let list = auth::client(Scope::Admin).await?.list_tokens().await?;
    let tokens: Vec<output::Token> = list
        .tokens
        .into_iter()
        .map(|token| output::Token {
            id: token.id,
            name: token.name,
            scope: token.scope,
            created_at: token.created_at,
            last_used_at: token.last_used_at,
        })
        .collect();
    if json {
        return output::json(&output::Tokens { version: JSON_VERSION, tokens });
    }
    println!("{:>6}  {:<8}  {:<20}  {:<20}  NAME", "ID", "SCOPE", "CREATED", "LAST USED");
    for token in &tokens {
        let used = token.last_used_at.map_or_else(|| "never".to_owned(), format_utc);
        println!(
            "{:>6}  {:<8}  {:<20}  {:<20}  {}",
            token.id,
            clean(&token.scope, 8),
            format_utc(token.created_at),
            used,
            clean(&token.name, 64)
        );
    }
    Ok(())
}

pub async fn mcp() -> Result<(), Failure> {
    crate::mcp::serve().await
}
