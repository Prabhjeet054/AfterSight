//! Phase 1 commands. They use the admin CLI session: that grant includes
//! `read_audio` and `chat`, which the read and control sessions do not.
//!
//! `audio enable` never acknowledges consent. A missing acknowledgement is
//! exit 5, with a pointer at the desktop consent flow.

use std::io::{self, Read, Write};

use aftersight_api::{AskEvent, Scope};
use serde::Serialize;

use crate::auth;
use crate::cli::{
    AskArgs, AudioAction, IndexAction, MeetingsAction, ModelsAction, SpeakersAction, TranscriptArgs,
};
use crate::exit::Failure;
use crate::output::{self, JSON_VERSION};
use crate::term::{clean, confirm};
use crate::time::{format_utc, now_ms};

pub async fn audio(action: AudioAction, json: bool) -> Result<(), Failure> {
    let client = auth::client(Scope::Admin).await?;
    match action {
        AudioAction::Status => {
            let status = client.audio_status().await?;
            if json {
                return output::json(&AudioView {
                    version: JSON_VERSION,
                    enabled: status.enabled,
                    muted: status.muted,
                    recording_possible: status.recording_possible,
                    jurisdiction: status.jurisdiction,
                    meeting: status.meeting.map(|meeting| meeting.id),
                });
            }
            println!(
                "audio {}  muted {}  recording {}",
                on(status.enabled),
                on(status.muted),
                on(status.recording_possible)
            );
            println!("jurisdiction {}", clean(&status.jurisdiction, 16));
            if let Some(meeting) = status.meeting {
                println!("meeting {}", meeting.id);
            }
        }
        AudioAction::Enable => {
            let status = client.audio_enable().await?;
            print_audio_change(json, status.enabled, status.muted)?;
        }
        AudioAction::Disable => {
            let status = client.audio_disable().await?;
            print_audio_change(json, status.enabled, status.muted)?;
        }
        AudioAction::Mute { minutes } => {
            let state = client.audio_mute_for(true, minutes).await?;
            print_mute(json, &state)?;
        }
        AudioAction::Unmute => {
            let state = client.audio_mute(false).await?;
            print_mute(json, &state)?;
        }
    }
    Ok(())
}

pub async fn meetings(action: MeetingsAction, json: bool) -> Result<(), Failure> {
    let client = auth::client(Scope::Admin).await?;
    match action {
        MeetingsAction::List { since } => {
            let from = since.map(|window| now_ms().saturating_sub(window));
            let page = client.meetings(from, None, 50, None).await?;
            if json {
                return output::json(&MeetingsView {
                    version: JSON_VERSION,
                    untrusted: true,
                    meetings: page
                        .meetings
                        .iter()
                        .map(|meeting| MeetingView {
                            id: meeting.id,
                            title: meeting.title.clone(),
                            started_at: meeting.started_at,
                            ended_at: meeting.ended_at,
                            transcripts: meeting.transcripts,
                        })
                        .collect(),
                    next: page.next,
                });
            }
            if page.meetings.is_empty() {
                println!("No meetings.");
                return Ok(());
            }
            for meeting in &page.meetings {
                let title = meeting
                    .title
                    .as_deref()
                    .map_or_else(String::new, |title| format!("  {}", clean(title, 80)));
                println!(
                    "{}  {} to {}{title}",
                    meeting.id,
                    format_utc(meeting.started_at),
                    meeting.ended_at.map_or_else(|| "now".to_owned(), format_utc)
                );
            }
        }
        MeetingsAction::Show { id } => show_meeting(&client, id, json).await?,
        MeetingsAction::Forget { id, yes } => {
            if !yes {
                let question = format!("This permanently deletes meeting {id} and its transcript.");
                if !confirm(&question, "forget")? {
                    return Err(Failure::error("cancelled; nothing was deleted"));
                }
            }
            let result = client.forget_meeting(id).await?;
            if json {
                return output::json(&ForgottenMeeting {
                    version: JSON_VERSION,
                    meeting: result.meeting,
                    deleted_transcripts: result.deleted_transcripts,
                });
            }
            println!(
                "Deleted meeting {} ({} transcript segment(s)).",
                result.meeting, result.deleted_transcripts
            );
        }
        MeetingsAction::Start => {
            let started = client.meeting_override(true).await?;
            if json {
                return output::json(&MeetingIdView {
                    version: JSON_VERSION,
                    meeting: started.meeting,
                });
            }
            println!("Meeting {} started.", started.meeting);
        }
        MeetingsAction::Stop => {
            let stopped = client.meeting_override(false).await?;
            if json {
                return output::json(&MeetingIdView {
                    version: JSON_VERSION,
                    meeting: stopped.meeting,
                });
            }
            println!("Meeting {} stopped.", stopped.meeting);
        }
    }
    Ok(())
}

pub async fn transcripts(args: TranscriptArgs, json: bool) -> Result<(), Failure> {
    if args.query.trim().is_empty() {
        return Err(Failure::usage("the search query is empty"));
    }
    let from = args.since.map(|window| now_ms().saturating_sub(window));
    let page = auth::client(Scope::Admin)
        .await?
        .transcripts(&args.query, from, None, args.speaker, 50, None)
        .await?;
    if json {
        return output::json(&TranscriptsView {
            version: JSON_VERSION,
            untrusted: true,
            hits: page
                .hits
                .iter()
                .map(|hit| TranscriptView {
                    id: hit.id,
                    start_ts: hit.start_ts,
                    meeting: hit.meeting,
                    speaker: hit.speaker.as_ref().map(|speaker| speaker.label.clone()),
                    snippet: hit.snippet.clone(),
                })
                .collect(),
            next: page.next,
        });
    }
    if page.hits.is_empty() {
        println!("No matches.");
        return Ok(());
    }
    for hit in &page.hits {
        let speaker = hit
            .speaker
            .as_ref()
            .map_or_else(|| "unknown".to_owned(), |speaker| clean(&speaker.label, 64));
        println!("{}  {}  {speaker}", hit.id, format_utc(hit.start_ts));
        println!("    {}", clean(&hit.snippet, 200));
    }
    Ok(())
}

pub async fn models(action: ModelsAction, json: bool) -> Result<(), Failure> {
    let client = auth::client(Scope::Admin).await?;
    match action {
        ModelsAction::List => {
            let list = client.models().await?;
            if json {
                return output::json(&ModelsView {
                    version: JSON_VERSION,
                    models: list
                        .models
                        .iter()
                        .map(|model| ModelView {
                            id: model.id.clone(),
                            kind: model.kind.clone(),
                            installed: model.installed,
                        })
                        .collect(),
                });
            }
            for model in &list.models {
                println!(
                    "{}  {}  {}",
                    model.id,
                    model.kind,
                    if model.installed { "installed" } else { "not installed" }
                );
            }
        }
        ModelsAction::Install { id } => {
            client
                .install_model(&id, |event| {
                    eprintln!("{}  {}/{}", event.phase, event.done_bytes, event.total_bytes);
                })
                .await?;
            if json {
                return output::json(&Installed { version: JSON_VERSION, id, installed: true });
            }
            println!("Installed.");
        }
        ModelsAction::Remove { id } => {
            let removed = client.remove_model(&id).await?;
            if json {
                return output::json(&Installed {
                    version: JSON_VERSION,
                    id,
                    installed: !removed.removed,
                });
            }
            println!("Removed.");
        }
        ModelsAction::Verify => {
            let report = client.verify_models().await?;
            let failed: Vec<&aftersight_api::VerifiedModel> =
                report.models.iter().filter(|model| !model.ok).collect();
            if json {
                output::json(&VerifyView {
                    version: JSON_VERSION,
                    ok: failed.is_empty(),
                    models: report
                        .models
                        .iter()
                        .map(|model| VerifyRow {
                            id: model.id.clone(),
                            ok: model.ok,
                            code: model.code.map(|code| code.as_str().to_owned()),
                        })
                        .collect(),
                })?;
            } else if failed.is_empty() {
                println!("{} model(s) match the signed manifest.", report.models.len());
            } else {
                for model in &failed {
                    let code = model.code.map_or("AS-MODEL-003", |code| code.as_str());
                    eprintln!("{code}  {}  {}", model.id, model.message);
                    eprintln!("fix: aftersight models install {}", model.id);
                }
            }
            if !failed.is_empty() {
                let first = failed[0];
                return Err(Failure::error(format!(
                    "{} failed {}",
                    first.id,
                    first.code.map_or("AS-MODEL-003", |code| code.as_str())
                ))
                .with_fix_owned());
            }
        }
    }
    Ok(())
}

pub async fn index(action: IndexAction, json: bool) -> Result<(), Failure> {
    let client = auth::client(Scope::Admin).await?;
    match action {
        IndexAction::Status => {
            let health = client.health().await?;
            let index = health.index;
            if json {
                return output::json(&IndexView {
                    version: JSON_VERSION,
                    indexed: index.as_ref().map(|index| index.indexed),
                    total: index.as_ref().map(|index| index.total),
                    pending: index.as_ref().map(|index| index.pending),
                    lag_ms: index.as_ref().and_then(|index| index.lag_ms),
                    lagging: index.as_ref().is_some_and(|index| index.lagging),
                    paused: index.as_ref().is_some_and(|index| index.paused),
                    running: index.as_ref().is_some_and(|index| index.running),
                });
            }
            match index {
                Some(index) => println!(
                    "indexed {}/{}  pending {}  lag_ms {}  {}",
                    index.indexed,
                    index.total,
                    index.pending,
                    index.lag_ms.map_or_else(|| "-".to_owned(), |lag| lag.to_string()),
                    if index.lagging {
                        "lagging"
                    } else if index.paused {
                        "paused"
                    } else if index.running {
                        "running"
                    } else {
                        "idle"
                    }
                ),
                None => println!("The semantic index has not reported."),
            }
        }
        IndexAction::Rebuild { yes } => {
            if !yes && !confirm(
                "This drops every vector and rebuilds the semantic index. Captured text is kept.",
                "rebuild",
            )? {
                return Err(Failure::error("cancelled; the index was not rebuilt"));
            }
            let rebuilt = client.reindex().await?;
            if json {
                return output::json(&output::Reindex {
                    version: JSON_VERSION,
                    chunks_removed: rebuilt.chunks_removed,
                    rebuilding: rebuilt.rebuilding,
                });
            }
            println!("Rebuilding. {} chunk(s) removed.", rebuilt.chunks_removed);
        }
    }
    Ok(())
}

pub async fn ask(args: AskArgs, json: bool) -> Result<(), Failure> {
    let question = read_question(&args)?;
    let client = auth::client(Scope::Admin).await?;
    let settings = client.settings().await?;
    if !settings.llm.enabled {
        return Err(Failure::new(
            crate::exit::Exit::Disabled,
            "chat is turned off; turn it on in settings",
        )
        .with_fix(
            "Turn chat on in Settings and choose a local model, then run `aftersight ask` again.",
        ));
    }
    let (Some(name), Some(digest)) = (settings.llm.model, settings.llm.model_digest) else {
        return Err(Failure::new(
            crate::exit::Exit::Disabled,
            "no chat model is chosen; choose one in settings",
        )
        .with_fix(
            "Turn chat on in Settings and choose a local model, then run `aftersight ask` again.",
        ));
    };
    eprintln!("local model: {name}@{digest}");
    let mut citations = Vec::new();
    let done = client
        .ask(&question, 0, |event| match event {
            AskEvent::Token(token) if !json => {
                print!("{token}");
                let _ = io::stdout().flush();
            }
            AskEvent::Token(_) => {}
            AskEvent::Citation { id, kind, source_id, ts } => {
                citations.push(CitationView { id, kind, source_id, ts });
            }
        })
        .await?;
    if json {
        return output::json(&AskView {
            version: JSON_VERSION,
            untrusted: true,
            model: name,
            digest,
            text: done.text,
            grounded: done.grounded,
            not_found: done.not_found,
            citations,
        });
    }
    println!();
    for citation in &citations {
        println!("citation {} {} {}", citation.id, citation.kind, citation.source_id);
    }
    if !done.grounded {
        println!("not grounded");
    }
    Ok(())
}

pub async fn speakers(action: SpeakersAction, json: bool) -> Result<(), Failure> {
    let client = auth::client(Scope::Admin).await?;
    match action {
        SpeakersAction::List => {
            let list = client.speakers().await?;
            if json {
                return output::json(&SpeakersView {
                    version: JSON_VERSION,
                    untrusted: true,
                    speakers: list
                        .speakers
                        .iter()
                        .map(|speaker| SpeakerView {
                            id: speaker.id,
                            label: speaker.label.clone(),
                            named: speaker.named,
                        })
                        .collect(),
                });
            }
            for speaker in &list.speakers {
                println!("{}  {}", speaker.id, clean(&speaker.label, 64));
            }
        }
        SpeakersAction::Rename { id, label } => {
            let renamed = client.rename_speaker(id, Some(&label)).await?;
            if json {
                return output::json(&Renamed {
                    version: JSON_VERSION,
                    id: renamed.id,
                    label: renamed.label,
                });
            }
            println!(
                "Speaker {} is {}.",
                renamed.id,
                renamed.label.as_deref().unwrap_or("unnamed")
            );
        }
        SpeakersAction::Merge { keep, merge, yes } => {
            if !yes
                && !confirm(
                    &format!("This merges speaker {merge} into {keep} and deletes {merge}."),
                    "merge",
                )?
            {
                return Err(Failure::error("cancelled; nothing was merged"));
            }
            let merged = client.merge_speakers(keep, merge).await?;
            if json {
                return output::json(&Merged {
                    version: JSON_VERSION,
                    keep: merged.keep,
                    merged: merged.merged,
                });
            }
            println!("Speaker {} is now part of {}.", merged.merged, merged.keep);
        }
        SpeakersAction::Delete { id, yes } => {
            if !yes && !confirm(&format!("This deletes speaker {id}."), "delete")? {
                return Err(Failure::error("cancelled; nothing was deleted"));
            }
            let deleted = client.delete_speaker(id).await?;
            if json {
                return output::json(&Deleted {
                    version: JSON_VERSION,
                    id: deleted.id,
                    deleted: deleted.deleted,
                });
            }
            println!("Deleted speaker {}.", deleted.id);
        }
    }
    Ok(())
}

async fn show_meeting(
    client: &aftersight_api::LocalClient,
    id: i64,
    json: bool,
) -> Result<(), Failure> {
    let mut cursor = None;
    let mut turns = Vec::new();
    let mut meeting = None;
    for _ in 0..50 {
        let page = client.meeting(id, 200, cursor.as_deref()).await?;
        if meeting.is_none() {
            meeting = Some(page.meeting);
        }
        let more = page.next.clone();
        turns.extend(page.turns);
        if more.is_none() {
            break;
        }
        cursor = more;
    }
    let meeting = meeting.ok_or_else(|| Failure::error("the meeting was not found"))?;
    if json {
        return output::json(&MeetingShow {
            version: JSON_VERSION,
            untrusted: true,
            id: meeting.id,
            title: meeting.title,
            turns: turns
                .iter()
                .map(|turn| TurnView {
                    id: turn.id,
                    start_ts: turn.start_ts,
                    speaker: turn.speaker.as_ref().map(|speaker| speaker.label.clone()),
                    text: turn.text.clone(),
                })
                .collect(),
        });
    }
    if let Some(title) = &meeting.title {
        println!("{}", clean(title, 120));
    }
    for turn in &turns {
        let speaker = turn
            .speaker
            .as_ref()
            .map_or_else(|| "unknown".to_owned(), |speaker| clean(&speaker.label, 64));
        println!("{speaker}  {}", format_utc(turn.start_ts));
        println!("    {}", clean(&turn.text, 400));
    }
    Ok(())
}

fn read_question(args: &AskArgs) -> Result<String, Failure> {
    let typed = match (&args.question, args.stdin) {
        (Some(_), true) => {
            return Err(Failure::usage("pass the question as an argument or with --stdin"));
        }
        (Some(question), false) => question.clone(),
        (None, true) => {
            let mut buf = String::new();
            io::stdin()
                .read_to_string(&mut buf)
                .map_err(|_| Failure::error("could not read the question from stdin"))?;
            buf.trim().to_owned()
        }
        (None, false) => return Err(Failure::usage("pass a question, or --stdin")),
    };
    if typed.is_empty() {
        return Err(Failure::usage("the question is empty"));
    }
    let mut question = typed;
    if let Some(since) = args.since {
        question.push_str(&since_phrase(since));
    }
    if question.chars().count() > 2000 {
        return Err(Failure::usage("the question is longer than 2000 characters"));
    }
    Ok(question)
}

fn since_phrase(ms: i64) -> String {
    const MINUTE: i64 = 60_000;
    const HOUR: i64 = 60 * MINUTE;
    const DAY: i64 = 24 * HOUR;
    if ms % DAY == 0 {
        format!(" in the last {} days", ms / DAY)
    } else if ms % HOUR == 0 {
        format!(" in the last {} hours", ms / HOUR)
    } else {
        format!(" in the last {} minutes", (ms / MINUTE).max(1))
    }
}

fn on(value: bool) -> &'static str {
    if value {
        "on"
    } else {
        "off"
    }
}

fn print_audio_change(json: bool, enabled: bool, muted: bool) -> Result<(), Failure> {
    if json {
        return output::json(&AudioChange { version: JSON_VERSION, enabled, muted });
    }
    println!("audio {}  muted {}", on(enabled), on(muted));
    Ok(())
}

fn print_mute(json: bool, state: &aftersight_api::MuteState) -> Result<(), Failure> {
    if json {
        return output::json(&MuteView {
            version: JSON_VERSION,
            muted: state.muted,
            until: state.until,
        });
    }
    match state.until {
        Some(until) => println!("muted until {}", format_utc(until)),
        None if state.muted => println!("muted"),
        None => println!("unmuted"),
    }
    Ok(())
}

trait WithFixOwned {
    fn with_fix_owned(self) -> Self;
}

impl WithFixOwned for Failure {
    fn with_fix_owned(self) -> Self {
        self.with_fix("Run `aftersight models install` for the model id named above.")
    }
}

#[derive(Serialize)]
struct AudioView {
    version: u32,
    enabled: bool,
    muted: bool,
    recording_possible: bool,
    jurisdiction: String,
    meeting: Option<i64>,
}

#[derive(Serialize)]
struct AudioChange {
    version: u32,
    enabled: bool,
    muted: bool,
}

#[derive(Serialize)]
struct MuteView {
    version: u32,
    muted: bool,
    until: Option<i64>,
}

#[derive(Serialize)]
struct MeetingsView {
    version: u32,
    untrusted: bool,
    meetings: Vec<MeetingView>,
    next: Option<String>,
}

#[derive(Serialize)]
struct MeetingView {
    id: i64,
    title: Option<String>,
    started_at: i64,
    ended_at: Option<i64>,
    transcripts: u64,
}

#[derive(Serialize)]
struct MeetingShow {
    version: u32,
    untrusted: bool,
    id: i64,
    title: Option<String>,
    turns: Vec<TurnView>,
}

#[derive(Serialize)]
struct TurnView {
    id: i64,
    start_ts: i64,
    speaker: Option<String>,
    text: String,
}

#[derive(Serialize)]
struct ForgottenMeeting {
    version: u32,
    meeting: i64,
    deleted_transcripts: u64,
}

#[derive(Serialize)]
struct MeetingIdView {
    version: u32,
    meeting: i64,
}

#[derive(Serialize)]
struct TranscriptsView {
    version: u32,
    untrusted: bool,
    hits: Vec<TranscriptView>,
    next: Option<String>,
}

#[derive(Serialize)]
struct TranscriptView {
    id: i64,
    start_ts: i64,
    meeting: Option<i64>,
    speaker: Option<String>,
    snippet: String,
}

#[derive(Serialize)]
struct ModelsView {
    version: u32,
    models: Vec<ModelView>,
}

#[derive(Serialize)]
struct ModelView {
    id: String,
    kind: String,
    installed: bool,
}

#[derive(Serialize)]
struct Installed {
    version: u32,
    id: String,
    installed: bool,
}

#[derive(Serialize)]
struct VerifyView {
    version: u32,
    ok: bool,
    models: Vec<VerifyRow>,
}

#[derive(Serialize)]
struct VerifyRow {
    id: String,
    ok: bool,
    code: Option<String>,
}

#[derive(Serialize)]
struct IndexView {
    version: u32,
    indexed: Option<u64>,
    total: Option<u64>,
    pending: Option<u64>,
    lag_ms: Option<i64>,
    lagging: bool,
    paused: bool,
    running: bool,
}

#[derive(Serialize)]
struct AskView {
    version: u32,
    untrusted: bool,
    model: String,
    digest: String,
    text: String,
    grounded: bool,
    not_found: bool,
    citations: Vec<CitationView>,
}

#[derive(Serialize)]
struct CitationView {
    id: String,
    kind: String,
    source_id: i64,
    ts: Option<i64>,
}

#[derive(Serialize)]
struct SpeakersView {
    version: u32,
    untrusted: bool,
    speakers: Vec<SpeakerView>,
}

#[derive(Serialize)]
struct SpeakerView {
    id: i64,
    label: String,
    named: bool,
}

#[derive(Serialize)]
struct Renamed {
    version: u32,
    id: i64,
    label: Option<String>,
}

#[derive(Serialize)]
struct Merged {
    version: u32,
    keep: i64,
    merged: i64,
}

#[derive(Serialize)]
struct Deleted {
    version: u32,
    id: i64,
    deleted: bool,
}
