//! Reads a run's `--stats-json` file and server log, and writes the
//! per-run and summary files of `cargo xtask loopback`.
//!
//! The measure is the client's visibly corrupted refreshes: refreshes that
//! showed an eye's previous frame again (frozen), as docs/client.md defines
//! them. The client decodes no frame whose reference is missing.

use std::fmt::Write as _;
use std::fs;
use std::path::Path;

use anyhow::Result;
use kestrel_netsim::{Profile, Stats};
use serde_json::{Value, json};

use crate::loopback::ServerKind;

/// What every run of one invocation shares.
pub struct Setup {
    pub server: ServerKind,
    /// Flags passed to `kestrel-session`.
    pub session_args: Vec<String>,
    pub size: String,
    pub seconds: u32,
    pub refresh_hz: u32,
    pub commit: String,
}

#[derive(Debug, Default, Clone, Copy)]
pub struct EyeResult {
    /// Frame records.
    frames: u64,
    presented: u64,
    superseded: u64,
    lost: u64,
    skipped: u64,
    undecodable: u64,
    keyframes: u64,
    /// Frames that reference an older frame than the one before them.
    recovery_frames: u64,
    /// Frames the client held back from its decoder because their reference
    /// was not decoded.
    unreferenced: u64,
    refreshes: u64,
    frozen: u64,
    reassembly_complete: u64,
    reassembly_recovered: u64,
    reassembly_lost: u64,
}

impl EyeResult {
    fn missing(&self) -> u64 {
        self.lost + self.skipped + self.undecodable
    }

    fn corrupted(&self) -> u64 {
        self.frozen
    }

    fn json(&self) -> Value {
        json!({
            "frames": self.frames,
            "presented": self.presented,
            "superseded": self.superseded,
            "lost": self.lost,
            "skipped": self.skipped,
            "undecodable": self.undecodable,
            "keyframes": self.keyframes,
            "recovery_frames": self.recovery_frames,
            "unreferenced": self.unreferenced,
            "refreshes": self.refreshes,
            "frozen": self.frozen,
            "corrupted": self.corrupted(),
            "reassembly": {
                "complete": self.reassembly_complete,
                "recovered": self.reassembly_recovered,
                "lost": self.reassembly_lost,
            },
        })
    }
}

#[derive(Debug)]
pub struct RunResult {
    profile: &'static str,
    seed: u64,
    /// The machine's 1-minute load average when the run started.
    load_average: Option<f64>,
    /// `None` if the client was stopped or killed by a signal.
    client_exit: Option<i32>,
    eyes: [EyeResult; 2],
    recovery_requests: u64,
    /// Server to client, then client to server.
    relay: [Stats; 2],
    /// Median over the session's 5 s windows of `commit_to_decoded` p50 and
    /// p99 in ms, leaving out the first window and windows under 80 fps.
    commit_to_decoded: Option<(f64, f64)>,
    /// Median over the session's 5 s windows, leaving out the first, of the
    /// bitrate of both eyes' frames.
    session_mbit_per_s: Option<f64>,
    /// Medians over the same windows of each eye's encoder bitrate in Mbit/s
    /// and of the parity ratio.
    encoder_mbit_per_s: Option<f64>,
    parity: Option<f64>,
    /// Times the delay gradient lowered the send rate, from the last window.
    rate_decreases: Option<u64>,
    /// The signals that lowered it, as the last window names them.
    rate_causes: Option<String>,
}

impl RunResult {
    pub fn new(
        profile: &'static str,
        seed: u64,
        load_average: Option<f64>,
        client_exit: Option<i32>,
        records: &str,
        server_log: &str,
        relay: [Stats; 2],
    ) -> Self {
        let server_log = strip_ansi(server_log);
        Self {
            profile,
            seed,
            load_average,
            client_exit,
            eyes: eyes(records),
            recovery_requests: server_log
                .lines()
                .filter(|line| line.contains("asked to recover"))
                .count() as u64,
            relay,
            commit_to_decoded: commit_to_decoded(&server_log),
            session_mbit_per_s: session_mbit_per_s(&server_log),
            encoder_mbit_per_s: rate_median(&server_log, "bitrate_mbit_per_s"),
            parity: rate_median(&server_log, "parity"),
            rate_decreases: rate_windows(&server_log)
                .last()
                .and_then(|window| field(&window, "decreases")?.parse().ok()),
            rate_causes: rate_windows(&server_log)
                .last()
                .and_then(|window| field(&window, "causes").map(str::to_owned)),
        }
    }

    fn refreshes(&self) -> u64 {
        self.eyes.iter().map(|eye| eye.refreshes).sum()
    }

    fn corrupted(&self) -> u64 {
        self.eyes.iter().map(EyeResult::corrupted).sum()
    }

    /// Corrupted refreshes of both eyes as a percentage of their refreshes.
    fn corrupted_percent(&self) -> f64 {
        percent(self.corrupted(), self.refreshes())
    }

    pub fn headline(&self) -> String {
        let [left, right] = self.eyes;
        format!(
            "corrupted {:.2}% ({}/{} of {}/{} refreshes), missing {}/{}, keyframes {}/{}, \
             recovery frames {}/{}, dropped {}/{}, client exit {:?}",
            self.corrupted_percent(),
            left.corrupted(),
            right.corrupted(),
            left.refreshes,
            right.refreshes,
            left.missing(),
            right.missing(),
            left.keyframes,
            right.keyframes,
            left.recovery_frames,
            right.recovery_frames,
            self.relay[0].dropped,
            self.relay[1].dropped,
            self.client_exit,
        )
    }

    fn json(&self) -> Value {
        let relay = |stats: Stats| {
            json!({
                "forwarded": stats.forwarded,
                "forwarded_bytes": stats.forwarded_bytes,
                "dropped": stats.dropped,
                "queue_full": stats.queue_full,
            })
        };
        json!({
            "profile": self.profile,
            "seed": self.seed,
            "load_average": self.load_average,
            "client_exit": self.client_exit,
            "left": self.eyes[0].json(),
            "right": self.eyes[1].json(),
            "corrupted_percent": self.corrupted_percent(),
            "recovery_requests": self.recovery_requests,
            "server_to_client": relay(self.relay[0]),
            "client_to_server": relay(self.relay[1]),
            "session_mbit_per_s": self.session_mbit_per_s,
            "encoder_mbit_per_s": self.encoder_mbit_per_s,
            "parity": self.parity,
            "rate_decreases": self.rate_decreases,
            "rate_causes": self.rate_causes,
            "commit_to_decoded_ms": self.commit_to_decoded.map(|(p50, p99)| json!({
                "p50": p50,
                "p99": p99,
            })),
        })
    }
}

/// Counts per eye from the client's records and its last counts line.
fn eyes(records: &str) -> [EyeResult; 2] {
    let mut eyes = [EyeResult::default(); 2];
    let mut last_counts = None;
    for line in records.lines() {
        let Ok(record) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        let eye = match record["eye"].as_str() {
            Some("left") => &mut eyes[0],
            Some("right") => &mut eyes[1],
            _ => {
                if record.get("display").is_some() {
                    last_counts = Some(record);
                }
                continue;
            }
        };
        eye.frames += 1;
        match record["outcome"].as_str() {
            Some("presented") => eye.presented += 1,
            Some("superseded") => eye.superseded += 1,
            Some("lost") => eye.lost += 1,
            Some("skipped") => eye.skipped += 1,
            Some("undecodable") => eye.undecodable += 1,
            _ => {}
        }
        if record["keyframe"] == true {
            eye.keyframes += 1;
        }
        if record["reference_broken"] == true {
            eye.unreferenced += 1;
        }
        // Frame indexes wrap at 2^32.
        if let (Some(frame), Some(reference)) =
            (record["frame"].as_u64(), record["reference"].as_u64())
            && (reference + 1) & u64::from(u32::MAX) != frame
        {
            eye.recovery_frames += 1;
        }
    }
    if let Some(counts) = last_counts {
        for (eye, name) in eyes.iter_mut().zip(["left", "right"]) {
            let display = &counts["display"][name];
            let reassembly = &counts["reassembly"][name];
            let count = |value: &Value| value.as_u64().unwrap_or(0);
            eye.refreshes = count(&display["refreshes"]);
            eye.frozen = count(&display["frozen"]);
            eye.reassembly_complete = count(&reassembly["complete"]);
            eye.reassembly_recovered = count(&reassembly["recovered"]);
            eye.reassembly_lost = count(&reassembly["lost"]);
        }
    }
    eyes
}

/// The session's 5 s telemetry windows after the first, as lists of
/// `name=value` fields.
fn session_windows(log: &str) -> impl Iterator<Item = Vec<(&str, &str)>> {
    windows(log, "stream timing")
}

/// The session's 5 s send rate windows after the first.
fn rate_windows(log: &str) -> impl Iterator<Item = Vec<(&str, &str)>> {
    windows(log, "stream rate")
}

fn windows<'a>(log: &'a str, message: &'a str) -> impl Iterator<Item = Vec<(&'a str, &'a str)>> {
    log.lines()
        .filter(move |line| line.contains(message))
        .skip(1)
        .map(|line| {
            line.split_whitespace()
                .filter_map(|token| token.split_once('='))
                .collect()
        })
}

/// The median of a send rate field over the session's windows.
fn rate_median(log: &str, name: &str) -> Option<f64> {
    let mut values: Vec<f64> = rate_windows(log)
        .filter_map(|window| field(&window, name)?.parse().ok())
        .collect();
    median(&mut values)
}

fn field<'a>(window: &[(&str, &'a str)], name: &str) -> Option<&'a str> {
    window
        .iter()
        .find_map(|(key, value)| (*key == name).then_some(*value))
}

/// The session's `commit_to_decoded` p50 and p99, each the median over its
/// 5 s windows at 80 fps or more, leaving out the first window.
fn commit_to_decoded(log: &str) -> Option<(f64, f64)> {
    let mut p50s = Vec::new();
    let mut p99s = Vec::new();
    for window in session_windows(log) {
        let fps: f64 = field(&window, "fps").and_then(|fps| fps.parse().ok())?;
        if fps < 80.0 {
            continue;
        }
        let Some((p50, p99)) =
            field(&window, "commit_to_decoded").and_then(|value| value.split_once('/'))
        else {
            continue;
        };
        if let (Ok(p50), Ok(p99)) = (p50.parse(), p99.parse()) {
            p50s.push(p50);
            p99s.push(p99);
        }
    }
    Some((median(&mut p50s)?, median(&mut p99s)?))
}

/// The median of the session's bitrate over its 5 s windows, leaving out
/// the first.
fn session_mbit_per_s(log: &str) -> Option<f64> {
    let mut rates: Vec<f64> = session_windows(log)
        .filter_map(|window| field(&window, "mbit_per_s")?.parse().ok())
        .collect();
    median(&mut rates)
}

fn median(values: &mut [f64]) -> Option<f64> {
    values.sort_by(f64::total_cmp);
    values.get(values.len() / 2).copied()
}

/// `text` without ANSI escape sequences, which coloured logs contain.
fn strip_ansi(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars();
    while let Some(c) = chars.next() {
        if c == '\u{1b}' {
            for c in chars.by_ref() {
                if c.is_ascii_alphabetic() {
                    break;
                }
            }
        } else {
            out.push(c);
        }
    }
    out
}

#[expect(
    clippy::cast_precision_loss,
    reason = "counts of one run are far below 2^52"
)]
fn to_f64(count: u64) -> f64 {
    count as f64
}

fn percent(part: u64, whole: u64) -> f64 {
    if whole == 0 {
        0.0
    } else {
        to_f64(part) * 100.0 / to_f64(whole)
    }
}

pub fn write_run(dir: &Path, result: &RunResult) -> Result<()> {
    fs::write(
        dir.join("result.json"),
        serde_json::to_string_pretty(&result.json())?,
    )?;
    Ok(())
}

/// Mean, least and greatest of `values`.
fn spread(values: impl IntoIterator<Item = f64>) -> (f64, f64, f64) {
    let values: Vec<f64> = values.into_iter().collect();
    let mean = values.iter().sum::<f64>() / to_f64(values.len().max(1) as u64);
    let least = values.iter().copied().fold(f64::INFINITY, f64::min);
    let greatest = values.iter().copied().fold(f64::NEG_INFINITY, f64::max);
    (mean, least, greatest)
}

fn mean(values: impl IntoIterator<Item = f64>) -> f64 {
    spread(values).0
}

/// The mean of the values present, if any is.
fn mean_of_some(values: impl IntoIterator<Item = Option<f64>>) -> Option<f64> {
    let values: Vec<f64> = values.into_iter().flatten().collect();
    (!values.is_empty()).then(|| mean(values))
}

fn optional(value: Option<f64>) -> String {
    value.map_or_else(|| "-".to_owned(), |value| format!("{value:.1}"))
}

pub fn write_summary(
    out: &Path,
    setup: &Setup,
    profiles: &[Profile],
    results: &[RunResult],
) -> Result<()> {
    let runs: Vec<Value> = results.iter().map(RunResult::json).collect();
    let summary = json!({
        "server": setup.server.name(),
        "session_args": setup.session_args,
        "size": setup.size,
        "seconds": setup.seconds,
        "refresh_hz": setup.refresh_hz,
        "commit": setup.commit,
        "profiles": profiles.iter().map(|profile| json!({
            "name": profile.name,
            "description": profile.description,
        })).collect::<Vec<_>>(),
        "runs": runs,
    });
    fs::write(
        out.join("summary.json"),
        serde_json::to_string_pretty(&summary)?,
    )?;
    fs::write(out.join("summary.md"), markdown(setup, profiles, results)?)?;
    Ok(())
}

fn markdown(setup: &Setup, profiles: &[Profile], results: &[RunResult]) -> Result<String> {
    let mut md = String::new();
    writeln!(md, "# Loopback runs\n")?;
    writeln!(
        md,
        "{}{}, {} per eye at {} Hz, {} s per run, commit `{}`. Corrupted refreshes are frozen \
         refreshes of both eyes as a share of all their refreshes, as docs/client.md defines \
         them.\n",
        setup.server.name(),
        if setup.session_args.is_empty() {
            String::new()
        } else {
            format!(" with `{}`", setup.session_args.join(" "))
        },
        setup.size,
        setup.refresh_hz,
        setup.seconds,
        setup.commit,
    )?;
    writeln!(md, "| Profile | Impairment |\n|---|---|")?;
    for profile in profiles {
        writeln!(md, "| `{}` | {} |", profile.name, profile.description)?;
    }

    profile_table(&mut md, profiles, results)?;
    run_table(&mut md, results)?;
    Ok(md)
}

fn profile_table(md: &mut String, profiles: &[Profile], results: &[RunResult]) -> Result<()> {
    writeln!(
        md,
        "\n## By profile\n\nMeans over the runs, with the least and greatest run for the \
         corrupted share. Counts add both eyes.\n"
    )?;
    writeln!(
        md,
        "| Profile | Runs | Corrupted, % | Missing frames | Keyframes | Recovery frames | \
         Recovery requests | Held back | Dropped, server to client | Session Mbit/s | \
         Encoder Mbit/s per eye | Parity | Commit to decoded p50/p99, ms |"
    )?;
    writeln!(md, "|---|---|---|---|---|---|---|---|---|---|---|---|---|")?;
    for profile in profiles {
        let runs: Vec<&RunResult> = results
            .iter()
            .filter(|result| result.profile == profile.name)
            .collect();
        if runs.is_empty() {
            continue;
        }
        let both = |count: fn(&EyeResult) -> u64| {
            mean(
                runs.iter()
                    .map(|run| to_f64(run.eyes.iter().map(count).sum())),
            )
        };
        let (corrupted, least, greatest) = spread(runs.iter().map(|run| run.corrupted_percent()));
        let latency = runs
            .iter()
            .filter_map(|run| run.commit_to_decoded)
            .collect::<Vec<_>>();
        let latency = if latency.is_empty() {
            "-".to_owned()
        } else {
            format!(
                "{:.2}/{:.2}",
                mean(latency.iter().map(|(p50, _)| *p50)),
                mean(latency.iter().map(|(_, p99)| *p99))
            )
        };
        writeln!(
            md,
            "| `{}` | {} | {corrupted:.2} ({least:.2} to {greatest:.2}) | {:.1} | {:.1} | {:.1} | \
             {:.1} | {:.1} | {:.1} | {} | {} | {} | {latency} |",
            profile.name,
            runs.len(),
            both(EyeResult::missing),
            both(|eye| eye.keyframes),
            both(|eye| eye.recovery_frames),
            mean(runs.iter().map(|run| to_f64(run.recovery_requests))),
            both(|eye| eye.unreferenced),
            mean(runs.iter().map(|run| to_f64(run.relay[0].dropped))),
            optional(mean_of_some(runs.iter().map(|run| run.session_mbit_per_s))),
            optional(mean_of_some(runs.iter().map(|run| run.encoder_mbit_per_s))),
            mean_of_some(runs.iter().map(|run| run.parity))
                .map_or_else(|| "-".to_owned(), |parity| format!("{parity:.3}")),
        )?;
    }

    Ok(())
}

fn run_table(md: &mut String, results: &[RunResult]) -> Result<()> {
    writeln!(
        md,
        "\n## Runs\n\nLeft/right per eye. Dropped counts datagrams in each direction, with the \
         rate limit's full-queue drops in parentheses.\n"
    )?;
    writeln!(
        md,
        "| Profile | Seed | Corrupted, % | Refreshes | Frozen | Missing | Superseded | \
         Keyframes | Recovery frames | Requests | Held back | Reassembly lost | \
         Recovered by parity | Dropped down (queue) / up | Session Mbit/s | Encoder Mbit/s | \
         Rate decreases | Load | Client exit |"
    )?;
    writeln!(
        md,
        "|---|---|---|---|---|---|---|---|---|---|---|---|---|---|---|---|---|---|---|"
    )?;
    for run in results {
        let [left, right] = run.eyes;
        let pair = |count: fn(&EyeResult) -> u64| format!("{}/{}", count(&left), count(&right));
        let [down, up] = run.relay;
        writeln!(
            md,
            "| `{}` | {} | {:.2} | {} | {} | {} | {} | {} | {} | {} | {} | {} | {} | {} ({}) / {} \
             | {} | {} | {} | {} | {} |",
            run.profile,
            run.seed,
            run.corrupted_percent(),
            pair(|eye| eye.refreshes),
            pair(|eye| eye.frozen),
            pair(EyeResult::missing),
            pair(|eye| eye.superseded),
            pair(|eye| eye.keyframes),
            pair(|eye| eye.recovery_frames),
            run.recovery_requests,
            pair(|eye| eye.unreferenced),
            pair(|eye| eye.reassembly_lost),
            pair(|eye| eye.reassembly_recovered),
            down.dropped,
            down.queue_full,
            up.dropped,
            optional(run.session_mbit_per_s),
            optional(run.encoder_mbit_per_s),
            run.rate_decreases
                .map_or_else(|| "-".to_owned(), |count| count.to_string()),
            optional(run.load_average),
            run.client_exit
                .map_or_else(|| "stopped".to_owned(), |code| code.to_string()),
        )?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const RECORDS: &str = concat!(
        r#"{"eye":"left","frame":0,"outcome":"presented","keyframe":true,"reference":null}"#,
        "\n",
        r#"{"eye":"right","frame":0,"outcome":"presented","keyframe":true,"reference":null}"#,
        "\n",
        r#"{"eye":"left","frame":1,"outcome":"lost","keyframe":false,"reference":null}"#,
        "\n",
        r#"{"eye":"right","frame":1,"outcome":"superseded","keyframe":false,"reference":0}"#,
        "\n",
        r#"{"eye":"left","frame":2,"outcome":"skipped","keyframe":false,"reference":1,"reference_broken":true}"#,
        "\n",
        r#"{"eye":"left","frame":3,"outcome":"presented","keyframe":false,"reference":0}"#,
        "\n",
        r#"{"display":{"left":{"frozen":1,"refreshes":2},"right":{"frozen":0,"refreshes":2}},"reassembly":{"left":{"complete":1,"lost":1,"recovered":0},"right":{"complete":2,"lost":0,"recovered":0}}}"#,
        "\n",
    );

    #[test]
    fn counts_outcomes_and_takes_the_last_counts_line() {
        let [left, right] = eyes(RECORDS);
        assert_eq!(
            (left.frames, left.presented, left.lost, left.keyframes),
            (4, 2, 1, 1)
        );
        assert_eq!((right.superseded, right.missing()), (1, 0));
        assert_eq!((left.recovery_frames, right.recovery_frames), (1, 0));
        assert_eq!((left.unreferenced, left.missing()), (1, 2));
        assert_eq!((left.corrupted(), right.corrupted()), (1, 0));
        assert_eq!((left.reassembly_lost, right.reassembly_complete), (1, 2));
    }

    #[test]
    fn reads_session_windows_after_the_first_at_80_fps_or_more() {
        let log = "\
            \u{1b}[2mINFO\u{1b}[0m stream timing, p50/p99 in ms fps=60.0 commit_to_decoded=9.00/9.00\n\
            INFO stream timing, p50/p99 in ms fps=90.0 commit_to_decoded=5.00/7.00\n\
            INFO stream timing, p50/p99 in ms fps=79.0 commit_to_decoded=50.00/90.00\n\
            INFO stream timing, p50/p99 in ms fps=90.0 commit_to_decoded=6.00/8.00\n\
            INFO stream timing, p50/p99 in ms fps=90.1 commit_to_decoded=4.00/6.00\n\
            INFO Left eye asked to recover at frame Some(3) from Some(2)\n";
        let log = strip_ansi(log);
        assert_eq!(commit_to_decoded(&log), Some((5.0, 7.0)));
    }

    #[test]
    fn reads_rate_windows_after_the_first() {
        let log = "\
            INFO stream rate, each eye's encoder bitrate bitrate_mbit_per_s=50.00 parity=0.050 decreases=0\n\
            INFO stream rate, each eye's encoder bitrate bitrate_mbit_per_s=40.00 parity=0.100 decreases=1\n\
            INFO stream rate, each eye's encoder bitrate bitrate_mbit_per_s=30.00 parity=0.080 decreases=3\n\
            INFO stream rate, each eye's encoder bitrate bitrate_mbit_per_s=- parity=0.080 decreases=3 causes=trend:1,queue:2,loss:0\n";
        assert_eq!(rate_median(log, "bitrate_mbit_per_s"), Some(40.0));
        assert_eq!(rate_median(log, "parity"), Some(0.08));
        let last = rate_windows(log).last().expect("windows");
        assert_eq!(field(&last, "decreases"), Some("3"));
        assert_eq!(field(&last, "causes"), Some("trend:1,queue:2,loss:0"));
    }
}
