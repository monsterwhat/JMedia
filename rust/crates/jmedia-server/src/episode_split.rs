//! Splits a file that holds two episodes into two files, stream-copy only
//! (port of `Services/EpisodeSplitService.java`).
//!
//! Detection is delegated to `jmedia_core::split` (black frames, audio silence
//! and the midpoint prior identify the break); the cut is snapped to the
//! keyframe before that boundary and the source is archived under
//! `<home>/split-originals/<timestamp>/` so a bad cut is recoverable.

use std::path::{Path as StdPath, PathBuf};
use std::process::Stdio;
use std::sync::LazyLock;
use std::time::Duration;

use jmedia_core::split::{self, Candidate, EpisodeRange, TimeRange};
use regex::Regex;
use tokio::process::Command;
use tracing::{debug, error, info, warn};

use crate::AppState;

const DURATION_TOLERANCE_SECONDS: f64 = 3.0;
const MIN_PART_SECONDS: f64 = 30.0;
const DETECT_TIMEOUT_SECONDS: u64 = 900;
const SPLIT_TIMEOUT_SECONDS: u64 = 3600;

static BLACK: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"black_start:\s*([0-9.]+)\s+black_end:\s*([0-9.]+)").expect("black regex")
});
static SILENCE_START: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"silence_start:\s*(-?[0-9.]+)").expect("silence start regex"));
static SILENCE_END: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"silence_end:\s*(-?[0-9.]+)").expect("silence end regex"));

#[derive(Debug, Clone)]
pub struct SplitPlan {
    pub source: PathBuf,
    pub filename: String,
    pub first_episode: i32,
    pub last_episode: i32,
    pub duration_seconds: f64,
    pub primary: Option<Candidate>,
    pub cut_seconds: f64,
    pub second_cut_seconds: f64,
    pub reason: String,
}

impl SplitPlan {
    pub fn is_splittable(&self) -> bool {
        self.primary.is_some()
    }

    /// True when a preview sits between the two episodes and must come out.
    pub fn is_three_way(&self) -> bool {
        self.second_cut_seconds > 0.0 && self.second_cut_seconds > self.cut_seconds + 5.0
    }
}

/// Result of an applied split. `promo` is set only for a three-way cut.
#[derive(Debug, Clone)]
pub struct SplitOutcome {
    pub ok: bool,
    pub message: String,
    pub part_one: Option<PathBuf>,
    pub part_two: Option<PathBuf>,
    pub archived_original: Option<PathBuf>,
    pub promo: Option<PathBuf>,
    pub part_one_seconds: f64,
    pub part_two_seconds: f64,
    pub promo_sec: f64,
}

struct SplitOutput {
    container: &'static str,
    map_args: Vec<String>,
    post_copy_args: Vec<String>,
    faststart: bool,
    expected_streams: usize,
}

struct ExecResult {
    exit_code: i32,
    output: String,
}

impl ExecResult {
    fn tail(&self) -> String {
        let trimmed = self.output.trim();
        let chars: Vec<char> = trimmed.chars().collect();
        if chars.len() <= 300 {
            trimmed.to_string()
        } else {
            chars[chars.len() - 300..].iter().collect()
        }
    }
}

fn format6(seconds: f64) -> String {
    format!("{seconds:.6}")
}

fn round2(value: f64) -> f64 {
    (value * 100.0).round() / 100.0
}

async fn run_command(program: &str, args: &[String], timeout_seconds: u64) -> ExecResult {
    let mut cmd = Command::new(program);
    cmd.args(args);
    cmd.stdin(Stdio::null());
    cmd.stdout(Stdio::piped());
    cmd.stderr(Stdio::piped());
    cmd.kill_on_drop(true);
    match tokio::time::timeout(Duration::from_secs(timeout_seconds), cmd.output()).await {
        Ok(Ok(out)) => {
            let mut combined = String::from_utf8_lossy(&out.stdout).to_string();
            combined.push_str(&String::from_utf8_lossy(&out.stderr));
            ExecResult {
                exit_code: out.status.code().unwrap_or(-1),
                output: combined,
            }
        }
        Ok(Err(e)) => {
            error!("Split command failed to start ({}): {}", program, e);
            ExecResult {
                exit_code: -1,
                output: e.to_string(),
            }
        }
        Err(_) => {
            warn!(
                "Split command timed out after {}s: {}",
                timeout_seconds, program
            );
            ExecResult {
                exit_code: -1,
                output: String::new(),
            }
        }
    }
}

async fn find_ffprobe(state: &AppState) -> String {
    if let Some(ffmpeg) = state.ffmpeg.find_ffmpeg_executable().await {
        let derived = if ffmpeg.ends_with(".exe") {
            ffmpeg.replace("ffmpeg.exe", "ffprobe.exe")
        } else {
            ffmpeg.replace("ffmpeg", "ffprobe")
        };
        if tokio::fs::metadata(&derived)
            .await
            .map(|m| m.is_file())
            .unwrap_or(false)
        {
            return derived;
        }
    }
    "ffprobe".to_string()
}

async fn probe_duration(ffprobe: &str, file: &StdPath) -> f64 {
    let args: Vec<String> = vec![
        "-v".into(),
        "error".into(),
        "-show_entries".into(),
        "format=duration".into(),
        "-of".into(),
        "default=nw=1:nk=1".into(),
        file.to_string_lossy().to_string(),
    ];
    let result = run_command(ffprobe, &args, DETECT_TIMEOUT_SECONDS).await;
    let trimmed = result.output.trim();
    match trimmed.parse::<f64>() {
        Ok(v) => v,
        Err(_) => {
            warn!(
                "Could not read duration of {}: '{}'",
                file.display(),
                trimmed
            );
            0.0
        }
    }
}

async fn detect_blacks(ffmpeg: &str, file: &StdPath, start: f64, length: f64) -> Vec<TimeRange> {
    let args: Vec<String> = vec![
        "-hide_banner".into(),
        "-nostats".into(),
        "-loglevel".into(),
        "info".into(),
        "-ss".into(),
        format6(start),
        "-t".into(),
        format6(length),
        "-i".into(),
        file.to_string_lossy().to_string(),
        "-vf".into(),
        "blackdetect=d=0.35:pix_th=0.12".into(),
        "-an".into(),
        "-f".into(),
        "null".into(),
        "-".into(),
    ];
    let output = run_command(ffmpeg, &args, DETECT_TIMEOUT_SECONDS)
        .await
        .output;
    let mut ranges = Vec::new();
    for caps in BLACK.captures_iter(&output) {
        let (Some(begin), Some(end)) = (caps.get(1), caps.get(2)) else {
            continue;
        };
        if let (Ok(b), Ok(e)) = (begin.as_str().parse::<f64>(), end.as_str().parse::<f64>()) {
            ranges.push(TimeRange::new(b + start, e + start));
        }
    }
    ranges
}

async fn detect_silences(ffmpeg: &str, file: &StdPath, start: f64, length: f64) -> Vec<TimeRange> {
    let args: Vec<String> = vec![
        "-hide_banner".into(),
        "-nostats".into(),
        "-loglevel".into(),
        "info".into(),
        "-ss".into(),
        format6(start),
        "-t".into(),
        format6(length),
        "-i".into(),
        file.to_string_lossy().to_string(),
        "-af".into(),
        "silencedetect=n=-40dB:d=0.25".into(),
        "-vn".into(),
        "-f".into(),
        "null".into(),
        "-".into(),
    ];
    let output = run_command(ffmpeg, &args, DETECT_TIMEOUT_SECONDS)
        .await
        .output;
    let mut ranges = Vec::new();
    let mut open = -1.0f64;
    for line in output.lines() {
        if let Some(caps) = SILENCE_START.captures(line)
            && let Some(m) = caps.get(1)
            && let Ok(v) = m.as_str().parse::<f64>()
        {
            open = v + start;
            continue;
        }
        if let Some(caps) = SILENCE_END.captures(line)
            && open >= 0.0
            && let Some(m) = caps.get(1)
            && let Ok(v) = m.as_str().parse::<f64>()
        {
            ranges.push(TimeRange::new(open, v + start));
            open = -1.0;
        }
    }
    if open >= 0.0 {
        ranges.push(TimeRange::new(open, start + length));
    }
    ranges
}

async fn detect_keyframes(ffprobe: &str, file: &StdPath, start: f64, length: f64) -> Vec<f64> {
    let from = (start.floor() as i64).to_string();
    let span = ((length.ceil() as i64) + 2).to_string();
    let args: Vec<String> = vec![
        "-v".into(),
        "error".into(),
        "-read_intervals".into(),
        format!("{from}%+{span}"),
        "-select_streams".into(),
        "v:0".into(),
        "-show_entries".into(),
        "packet=pts_time,flags".into(),
        "-of".into(),
        "csv=p=0".into(),
        file.to_string_lossy().to_string(),
    ];
    let output = run_command(ffprobe, &args, DETECT_TIMEOUT_SECONDS)
        .await
        .output;
    let mut keyframes = Vec::new();
    for line in output.lines() {
        let parts: Vec<&str> = line.split(',').collect();
        if parts.len() < 2 || !parts[1].contains('K') {
            continue;
        }
        match parts[0].parse::<f64>() {
            Ok(v) => keyframes.push(v),
            Err(_) => debug!("Ignoring unparsable keyframe row '{}'", line),
        }
    }
    keyframes
}

async fn stream_types(ffprobe: &str, source: &StdPath) -> Vec<String> {
    let args: Vec<String> = vec![
        "-v".into(),
        "error".into(),
        "-show_entries".into(),
        "stream=codec_type".into(),
        "-of".into(),
        "csv=p=0".into(),
        source.to_string_lossy().to_string(),
    ];
    let output = run_command(ffprobe, &args, DETECT_TIMEOUT_SECONDS)
        .await
        .output;
    output
        .lines()
        .map(|l| l.trim().to_string())
        .filter(|l| !l.is_empty())
        .collect()
}

async fn subtitle_codecs(ffprobe: &str, source: &StdPath) -> Vec<String> {
    let args: Vec<String> = vec![
        "-v".into(),
        "error".into(),
        "-select_streams".into(),
        "s".into(),
        "-show_entries".into(),
        "stream=codec_name".into(),
        "-of".into(),
        "csv=p=0".into(),
        source.to_string_lossy().to_string(),
    ];
    let output = run_command(ffprobe, &args, DETECT_TIMEOUT_SECONDS)
        .await
        .output;
    output
        .lines()
        .map(|l| l.trim().to_string())
        .filter(|l| !l.is_empty())
        .collect()
}

fn is_text_subtitle(codec: &str) -> bool {
    matches!(
        codec,
        "subrip" | "srt" | "ass" | "ssa" | "mov_text" | "webvtt" | "text"
    )
}

async fn split_output(ffprobe: &str, source: &StdPath, output: &StdPath) -> Option<SplitOutput> {
    let name = output
        .file_name()
        .map(|n| n.to_string_lossy().to_lowercase())
        .unwrap_or_default();
    let types = stream_types(ffprobe, source).await;
    if name.ends_with(".mkv") {
        return Some(SplitOutput {
            container: "matroska",
            map_args: vec!["-map".into(), "0".into()],
            post_copy_args: vec![],
            faststart: false,
            expected_streams: types.len(),
        });
    }
    let codecs = subtitle_codecs(ffprobe, source).await;
    if codecs.iter().any(|c| !is_text_subtitle(c)) {
        return None;
    }
    let expected = types
        .iter()
        .filter(|t| matches!(t.as_str(), "video" | "audio" | "subtitle"))
        .count();
    if codecs.is_empty() {
        Some(SplitOutput {
            container: "mp4",
            map_args: vec!["-map".into(), "0:v".into(), "-map".into(), "0:a?".into()],
            post_copy_args: vec![],
            faststart: true,
            expected_streams: expected,
        })
    } else {
        Some(SplitOutput {
            container: "mp4",
            map_args: vec![
                "-map".into(),
                "0:v".into(),
                "-map".into(),
                "0:a?".into(),
                "-map".into(),
                "0:s?".into(),
            ],
            post_copy_args: vec!["-c:s".into(), "mov_text".into()],
            faststart: true,
            expected_streams: expected,
        })
    }
}

fn command(
    ffmpeg: &str,
    output: &SplitOutput,
    source: &StdPath,
    target: &StdPath,
    timing: &[&str],
) -> Vec<String> {
    let mut args: Vec<String> = Vec::new();
    args.push(ffmpeg.to_string());
    args.extend(
        ["-hide_banner", "-nostats", "-v", "error"]
            .iter()
            .map(|s| (*s).to_string()),
    );
    args.extend(timing.iter().map(|s| (*s).to_string()));
    args.push("-i".into());
    args.push(source.to_string_lossy().to_string());
    args.extend(output.map_args.iter().cloned());
    args.extend(
        ["-c", "copy", "-avoid_negative_ts", "make_zero"]
            .iter()
            .map(|s| (*s).to_string()),
    );
    args.extend(output.post_copy_args.iter().cloned());
    if output.faststart {
        args.extend(["-movflags", "+faststart"].iter().map(|s| (*s).to_string()));
    }
    args.extend(
        ["-f", output.container, "-y"]
            .iter()
            .map(|s| (*s).to_string()),
    );
    args.push(target.to_string_lossy().to_string());
    args
}

async fn verify_streams(
    ffprobe: &str,
    output: &SplitOutput,
    part_one: &StdPath,
    part_two: &StdPath,
) -> Option<String> {
    let first = stream_types(ffprobe, part_one).await.len();
    let second = stream_types(ffprobe, part_two).await.len();
    if first != output.expected_streams || second != output.expected_streams {
        return Some(format!(
            "stream count changed (source {}, parts {}/{})",
            output.expected_streams, first, second
        ));
    }
    None
}

fn verify(cut: f64, first: f64, second: f64, expected_second: f64) -> Option<String> {
    if first < MIN_PART_SECONDS || second < MIN_PART_SECONDS {
        return Some(format!(
            "a part is shorter than {}s",
            MIN_PART_SECONDS as i64
        ));
    }
    if (first - cut).abs() > DURATION_TOLERANCE_SECONDS {
        return Some(format!(
            "first part is {:.2}s but the cut was at {:.2}s",
            first, cut
        ));
    }
    if (second - expected_second).abs() > DURATION_TOLERANCE_SECONDS {
        return Some(format!(
            "second part is {:.2}s but {:.2}s was expected",
            second, expected_second
        ));
    }
    None
}

fn verify_three_way(first: f64, second: f64, promo: f64, total: f64) -> Option<String> {
    if first < MIN_PART_SECONDS || second < MIN_PART_SECONDS {
        return Some(format!(
            "a part is shorter than {}s",
            MIN_PART_SECONDS as i64
        ));
    }
    if promo < 10.0 {
        return Some("the preview segment is shorter than 10s".to_string());
    }
    let drift = (first + second + promo - total).abs();
    if drift > DURATION_TOLERANCE_SECONDS {
        return Some(format!(
            "parts do not tile the source (drift {:.2}s)",
            drift
        ));
    }
    None
}

async fn path_exists(path: &StdPath) -> bool {
    tokio::fs::try_exists(path).await.unwrap_or(false)
}

async fn move_replace(source: &StdPath, target: &StdPath) -> Result<(), std::io::Error> {
    if tokio::fs::try_exists(target).await.unwrap_or(false) {
        match tokio::fs::remove_file(target).await {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e),
        }
    }
    tokio::fs::rename(source, target).await
}

async fn delete_quietly(path: &StdPath) {
    match tokio::fs::remove_file(path).await {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => warn!("Could not remove temp file {}: {}", path.display(), e),
    }
}

async fn archive_directory(state: &AppState) -> Result<PathBuf, std::io::Error> {
    let stamp = chrono::Local::now().format("%Y%m%d-%H%M%S").to_string();
    let dir = state.config.home_dir.join("split-originals").join(stamp);
    tokio::fs::create_dir_all(&dir).await?;
    Ok(dir)
}

async fn archive_original(state: &AppState, source: &StdPath) -> Result<PathBuf, std::io::Error> {
    let dir = archive_directory(state).await?;
    let name = source
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_default();
    let target = dir.join(name);
    move_replace(source, &target).await?;
    info!(
        "Archived original {} -> {}",
        source.display(),
        target.display()
    );
    Ok(target)
}

async fn archive_promo(
    state: &AppState,
    temp: &StdPath,
    filename: &str,
) -> Result<PathBuf, std::io::Error> {
    let dir = archive_directory(state).await?;
    let base = match filename.rfind('.') {
        Some(idx) if idx > 0 => &filename[..idx],
        _ => filename,
    };
    let target = dir.join(format!("{base} - preview.mp4"));
    move_replace(temp, &target).await?;
    info!("Archived preview segment {}", target.display());
    Ok(target)
}

async fn fail_and_cleanup(plan: &SplitPlan, temps: &[PathBuf], message: &str) -> SplitOutcome {
    warn!("Split aborted for {}: {}", plan.source.display(), message);
    for temp in temps {
        delete_quietly(temp).await;
    }
    SplitOutcome {
        ok: false,
        message: message.to_string(),
        part_one: None,
        part_two: None,
        archived_original: None,
        promo: None,
        part_one_seconds: 0.0,
        part_two_seconds: 0.0,
        promo_sec: 0.0,
    }
}

/// Analyzes the file and returns the proposed split plan (no writes).
pub async fn analyze(state: &AppState, file: &StdPath) -> SplitPlan {
    let filename = file
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_default();
    let ffmpeg = state
        .ffmpeg
        .find_ffmpeg_executable()
        .await
        .unwrap_or_else(|| "ffmpeg".to_string());
    let ffprobe = find_ffprobe(state).await;
    let duration = probe_duration(&ffprobe, file).await;
    if duration <= 0.0 {
        warn!(
            "Split analysis: could not read a duration for {}",
            file.display()
        );
        return SplitPlan {
            source: file.to_path_buf(),
            filename,
            first_episode: 0,
            last_episode: 0,
            duration_seconds: 0.0,
            primary: None,
            cut_seconds: 0.0,
            second_cut_seconds: 0.0,
            reason: "could not read the file duration".to_string(),
        };
    }
    let Some(range) = split::episode_range(Some(&filename)) else {
        return SplitPlan {
            source: file.to_path_buf(),
            filename,
            first_episode: 0,
            last_episode: 0,
            duration_seconds: duration,
            primary: None,
            cut_seconds: 0.0,
            second_cut_seconds: 0.0,
            reason: "the filename does not declare an episode range".to_string(),
        };
    };
    if duration < MIN_PART_SECONDS * 2.0 {
        return SplitPlan {
            source: file.to_path_buf(),
            filename,
            first_episode: range.first,
            last_episode: range.last,
            duration_seconds: duration,
            primary: None,
            cut_seconds: 0.0,
            second_cut_seconds: 0.0,
            reason: "the file is too short to hold two episodes".to_string(),
        };
    }
    let window_start = duration * split::WINDOW_START_FRACTION;
    let window_length = duration * (split::WINDOW_END_FRACTION - split::WINDOW_START_FRACTION);
    let blacks = detect_blacks(&ffmpeg, file, window_start, window_length).await;
    let silences = detect_silences(&ffmpeg, file, window_start, window_length).await;
    let Some(candidate) = split::choose_candidate(&blacks, &silences, duration) else {
        info!(
            "Split analysis: no black+silence break near the midpoint of {}",
            file.display()
        );
        return SplitPlan {
            source: file.to_path_buf(),
            filename,
            first_episode: range.first,
            last_episode: range.last,
            duration_seconds: duration,
            primary: None,
            cut_seconds: 0.0,
            second_cut_seconds: 0.0,
            reason: "no fade-to-black with a matching audio gap near the midpoint".to_string(),
        };
    };
    let keyframes = detect_keyframes(&ffprobe, file, window_start, window_length).await;
    let cut = split::snap_to_keyframe(candidate.boundary_seconds, &keyframes);
    let trailing = split::choose_trailing_candidate(&blacks, &silences, duration, cut);
    let mut second_cut = 0.0;
    if let Some(trailing) = trailing {
        second_cut = split::snap_to_nearest_keyframe(trailing.boundary_seconds, &keyframes);
        info!(
            "Split analysis: {} -> preview {}s..{}s ({}s) between episodes",
            file.display(),
            format6(cut),
            format6(second_cut),
            format6(second_cut - cut)
        );
    }
    info!(
        "Split analysis: {} -> cut {}s (black {}s, silence {}s, {}s from midpoint)",
        file.display(),
        format6(cut),
        format6(candidate.black_seconds),
        format6(candidate.silence_seconds),
        format6(candidate.midpoint_distance_seconds)
    );
    let mut reason = format!("black frame with audio gap, snapped to keyframe {:.2}", cut);
    if second_cut > 0.0 {
        reason.push_str(&format!("; preview {:.2}..{:.2} removed", cut, second_cut));
    }
    SplitPlan {
        source: file.to_path_buf(),
        filename,
        first_episode: range.first,
        last_episode: range.last,
        duration_seconds: duration,
        primary: Some(candidate),
        cut_seconds: cut,
        second_cut_seconds: second_cut,
        reason,
    }
}

/// Applies a split plan: stream-copy cut into two parts, verify them, move
/// them into place and archive the source (and preview segment if three-way).
pub async fn apply(state: &AppState, plan: &SplitPlan, keep_original: bool) -> SplitOutcome {
    if !plan.is_splittable() {
        return SplitOutcome {
            ok: false,
            message: "nothing to split".to_string(),
            part_one: None,
            part_two: None,
            archived_original: None,
            promo: None,
            part_one_seconds: 0.0,
            part_two_seconds: 0.0,
            promo_sec: 0.0,
        };
    }
    let range = EpisodeRange::new(plan.first_episode, plan.last_episode);
    let Some(names) = split::part_names(&plan.filename, &range) else {
        return SplitOutcome {
            ok: false,
            message: "could not build output names".to_string(),
            part_one: None,
            part_two: None,
            archived_original: None,
            promo: None,
            part_one_seconds: 0.0,
            part_two_seconds: 0.0,
            promo_sec: 0.0,
        };
    };
    let directory = plan
        .source
        .parent()
        .map(StdPath::to_path_buf)
        .unwrap_or_else(|| PathBuf::from("."));
    let part_one = directory.join(&names[0]);
    let part_two = directory.join(&names[1]);
    if path_exists(&part_one).await || path_exists(&part_two).await {
        warn!(
            "Split refused for {}: output already exists ({} / {})",
            plan.source.display(),
            names[0],
            names[1]
        );
        return SplitOutcome {
            ok: false,
            message: "an output file already exists".to_string(),
            part_one: Some(part_one),
            part_two: Some(part_two),
            archived_original: None,
            promo: None,
            part_one_seconds: 0.0,
            part_two_seconds: 0.0,
            promo_sec: 0.0,
        };
    }
    let three_way = plan.is_three_way();
    let temp_one = directory.join(format!("{}.split.tmp", names[0]));
    let temp_two = directory.join(format!("{}.split.tmp", names[1]));
    let temp_promo = if three_way {
        Some(directory.join(format!("{}.promo.tmp", names[0])))
    } else {
        None
    };
    let mut temps = vec![temp_one.clone(), temp_two.clone()];
    if let Some(temp) = &temp_promo {
        temps.push(temp.clone());
    }
    let ffprobe = find_ffprobe(state).await;
    let Some(output) = split_output(&ffprobe, &plan.source, &part_one).await else {
        return SplitOutcome {
            ok: false,
            message: "bitmap subtitles cannot be stored in MP4 without dropping them; split this file manually".to_string(),
            part_one: Some(part_one),
            part_two: Some(part_two),
            archived_original: None,
            promo: None,
            part_one_seconds: 0.0,
            part_two_seconds: 0.0,
            promo_sec: 0.0,
        };
    };
    let Some(ffmpeg) = state.ffmpeg.find_ffmpeg_executable().await else {
        return fail_and_cleanup(plan, &temps, "ffmpeg not found").await;
    };
    let cut = plan.cut_seconds;
    let second_cut = if three_way {
        plan.second_cut_seconds
    } else {
        cut
    };
    let cut_arg = format6(cut);
    let first_args = command(&ffmpeg, &output, &plan.source, &temp_one, &["-t", &cut_arg]);
    let first = run_command(&first_args[0], &first_args[1..], SPLIT_TIMEOUT_SECONDS).await;
    if first.exit_code != 0 {
        return fail_and_cleanup(
            plan,
            &temps,
            &format!("first part failed: {}", first.tail()),
        )
        .await;
    }
    if three_way {
        let preview_temp = temp_promo.as_ref().expect("promo temp path");
        let span_arg = format6(second_cut - cut);
        let preview_args = command(
            &ffmpeg,
            &output,
            &plan.source,
            preview_temp,
            &["-ss", &cut_arg, "-t", &span_arg],
        );
        let preview =
            run_command(&preview_args[0], &preview_args[1..], SPLIT_TIMEOUT_SECONDS).await;
        if preview.exit_code != 0 {
            return fail_and_cleanup(
                plan,
                &temps,
                &format!("preview extraction failed: {}", preview.tail()),
            )
            .await;
        }
    }
    let second_cut_arg = format6(second_cut);
    let second_args = command(
        &ffmpeg,
        &output,
        &plan.source,
        &temp_two,
        &["-ss", &second_cut_arg],
    );
    let second = run_command(&second_args[0], &second_args[1..], SPLIT_TIMEOUT_SECONDS).await;
    if second.exit_code != 0 {
        return fail_and_cleanup(
            plan,
            &temps,
            &format!("second part failed: {}", second.tail()),
        )
        .await;
    }
    if let Some(problem) = verify_streams(&ffprobe, &output, &temp_one, &temp_two).await {
        return fail_and_cleanup(plan, &temps, &problem).await;
    }
    let first_seconds = probe_duration(&ffprobe, &temp_one).await;
    let second_seconds = probe_duration(&ffprobe, &temp_two).await;
    let promo_seconds = match &temp_promo {
        Some(temp) => probe_duration(&ffprobe, temp).await,
        None => 0.0,
    };
    let problem = if three_way {
        verify_three_way(
            first_seconds,
            second_seconds,
            promo_seconds,
            plan.duration_seconds,
        )
    } else {
        verify(
            cut,
            first_seconds,
            second_seconds,
            plan.duration_seconds - cut,
        )
    };
    if let Some(problem) = problem {
        return fail_and_cleanup(plan, &temps, &problem).await;
    }
    if let Err(e) = move_replace(&temp_one, &part_one).await {
        error!("Split failed for {}: {}", plan.source.display(), e);
        return fail_and_cleanup(plan, &temps, &e.to_string()).await;
    }
    if let Err(e) = move_replace(&temp_two, &part_two).await {
        error!("Split failed for {}: {}", plan.source.display(), e);
        return fail_and_cleanup(plan, &temps, &e.to_string()).await;
    }
    let archived = if keep_original {
        match archive_original(state, &plan.source).await {
            Ok(path) => Some(path),
            Err(e) => {
                error!("Split failed for {}: {}", plan.source.display(), e);
                return fail_and_cleanup(plan, &temps, &e.to_string()).await;
            }
        }
    } else {
        None
    };
    let promo = if three_way {
        match archive_promo(
            state,
            temp_promo.as_ref().expect("promo temp path"),
            &plan.filename,
        )
        .await
        {
            Ok(path) => Some(path),
            Err(e) => {
                error!("Split failed for {}: {}", plan.source.display(), e);
                return fail_and_cleanup(plan, &temps, &e.to_string()).await;
            }
        }
    } else {
        None
    };
    info!(
        "Split complete: {} -> {} ({}s) + {} ({}s){}, cut at {}s",
        plan.source
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_default(),
        part_one
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_default(),
        format6(first_seconds),
        part_two
            .file_name()
            .map(|n| n.to_string_lossy().to_string())
            .unwrap_or_default(),
        format6(second_seconds),
        if three_way {
            format!(", preview {}s removed,", format6(promo_seconds))
        } else {
            String::new()
        },
        format6(cut)
    );
    let message = if three_way {
        format!(
            "split at {}s with preview {}s removed",
            format6(cut),
            format6(promo_seconds)
        )
    } else {
        format!("split at {}s", format6(cut))
    };
    SplitOutcome {
        ok: true,
        message,
        part_one: Some(part_one),
        part_two: Some(part_two),
        archived_original: archived,
        promo,
        part_one_seconds: first_seconds,
        part_two_seconds: second_seconds,
        promo_sec: promo_seconds,
    }
}

/// JSON-ready rounded values used by the split endpoints.
pub fn round2_public(value: f64) -> f64 {
    round2(value)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn verifies_two_way_and_three_way_durations() {
        assert!(verify(600.0, 601.0, 599.5, 599.0).is_none());
        assert!(verify(600.0, 10.0, 599.0, 599.0).is_some());
        assert!(verify(600.0, 610.0, 599.0, 599.0).is_some());
        assert!(verify(600.0, 600.0, 590.0, 599.0).is_some());
        assert!(verify_three_way(600.0, 600.0, 35.0, 1235.0).is_none());
        assert!(verify_three_way(600.0, 600.0, 5.0, 1235.0).is_some());
        assert!(verify_three_way(600.0, 600.0, 35.0, 1245.0).is_some());
    }

    #[test]
    fn formats_and_rounds_like_java() {
        assert_eq!(format6(671.5), "671.500000");
        assert_eq!(round2(671.594), 671.59);
        assert_eq!(round2(12.345), 12.35);
    }
}
