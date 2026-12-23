//! A video's properties (codec, frame rate, frames, exact length), read with
//! ffprobe. For the wheel's INFO circle and the MCP server.

use super::{hide_console, Tools, EXE};
use serde::Serialize;
use serde_json::Value;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

#[derive(Serialize, Clone, Debug, PartialEq)]
pub struct Picture {
    pub codec: String,
    pub profile: Option<String>,
    pub width: u64,
    pub height: u64,
    /// The average over the whole clip.
    pub fps: Option<f64>,
    /// The same as a fraction, such as 30000/1001.
    pub fps_exact: Option<String>,
    pub variable_frame_rate: bool,
    /// None until it's been counted, for containers that don't store it.
    pub frames: Option<u64>,
    pub pixel_format: Option<String>,
    pub color_space: Option<String>,
}

#[derive(Serialize, Clone, Debug, PartialEq)]
pub struct Sound {
    pub codec: String,
    pub sample_rate: Option<u64>,
    pub channels: Option<u64>,
}

#[derive(Serialize, Clone, Debug, PartialEq)]
pub struct MediaInfo {
    pub duration_seconds: Option<f64>,
    pub bitrate: Option<u64>,
    pub size_bytes: Option<u64>,
    pub video: Option<Picture>,
    /// One entry per audio track.
    pub audio: Vec<Sound>,
}

/// ffprobe comes with FFmpeg, in the same folder.
pub fn ffprobe(tools: &Tools) -> Option<PathBuf> {
    let path = tools.ffmpeg.as_ref()?.with_file_name(format!("ffprobe{EXE}"));
    path.is_file().then_some(path)
}

/// Runs ffprobe, giving up as soon as `stop` says so: counting the frames of a
/// long recording can take a while.
fn ask(probe: &Path, args: &[&str], path: &Path, stop: &dyn Fn() -> bool) -> Result<Value, String> {
    let mut command = Command::new(probe);
    command.args(["-v", "error", "-of", "json"]).args(args).arg(path);
    command.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::null());
    hide_console(&mut command);
    let mut child = command.spawn().map_err(|e| format!("Couldn't start ffprobe: {e}"))?;
    let mut stdout = child.stdout.take().ok_or("No stdout pipe")?;
    let reader = std::thread::spawn(move || {
        let mut text = Vec::new();
        let _ = stdout.read_to_end(&mut text);
        text
    });
    let status = loop {
        if stop() {
            let _ = child.kill();
            let _ = child.wait();
            return Err("Cancelled".into());
        }
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) => std::thread::sleep(Duration::from_millis(15)),
            Err(e) => return Err(format!("ffprobe failed: {e}")),
        }
    };
    let text = reader.join().unwrap_or_default();
    if !status.success() {
        return Err("This file can't be read as a video".into());
    }
    serde_json::from_slice(&text).map_err(|e| format!("Can't read ffprobe's answer: {e}"))
}

/// ffprobe writes most numbers as text.
fn number<T: std::str::FromStr>(value: &Value) -> Option<T> {
    match value {
        Value::String(text) => text.parse().ok(),
        Value::Number(n) => n.to_string().parse().ok(),
        _ => None,
    }
}

fn text(value: &Value) -> Option<String> {
    value.as_str().filter(|s| !s.is_empty() && *s != "unknown").map(String::from)
}

/// "30000/1001" as 29.97. ffprobe writes "0/0" when it doesn't know.
fn ratio(value: &Value) -> Option<f64> {
    let (top, bottom) = value.as_str()?.split_once('/')?;
    let (top, bottom): (f64, f64) = (top.parse().ok()?, bottom.parse().ok()?);
    (top > 0.0 && bottom > 0.0).then(|| top / bottom)
}

/// The names people know, for the common codecs.
fn codec_name(stream: &Value) -> String {
    let name = stream["codec_name"].as_str().unwrap_or("unknown");
    match name {
        "h264" => "H.264".into(),
        "hevc" => "H.265 (HEVC)".into(),
        "mpeg4" => "MPEG-4".into(),
        "mpeg2video" => "MPEG-2".into(),
        "prores" => "ProRes".into(),
        "dnxhd" => "DNxHD".into(),
        "vorbis" => "Vorbis".into(),
        "opus" => "Opus".into(),
        pcm if pcm.starts_with("pcm_") => "PCM".into(),
        other => other.to_uppercase(),
    }
}

fn parse(answer: &Value) -> MediaInfo {
    let none = Vec::new();
    let streams = answer["streams"].as_array().unwrap_or(&none);
    // A cover picture is stored as a one-frame video stream.
    let is_cover = |s: &Value| s["disposition"]["attached_pic"] == 1;
    let video = streams.iter().find(|s| s["codec_type"] == "video" && !is_cover(s)).map(|s| {
        let average = ratio(&s["avg_frame_rate"]);
        let nominal = ratio(&s["r_frame_rate"]);
        // Interlaced video has a nominal rate of twice its frames.
        let interlaced = s["field_order"].as_str().is_some_and(|f| f != "progressive" && f != "unknown");
        let variable = match (average, nominal) {
            (Some(a), Some(n)) => !interlaced && (a - n).abs() / n > 0.002,
            _ => false,
        };
        let exact = if average.is_some() { &s["avg_frame_rate"] } else { &s["r_frame_rate"] };
        let fps = average.or(nominal);
        Picture {
            codec: codec_name(s),
            profile: text(&s["profile"]),
            width: number(&s["width"]).unwrap_or(0),
            height: number(&s["height"]).unwrap_or(0),
            fps,
            fps_exact: fps.and_then(|_| text(exact)),
            variable_frame_rate: variable,
            frames: number(&s["nb_frames"]).filter(|n: &u64| *n > 0),
            pixel_format: text(&s["pix_fmt"]),
            color_space: text(&s["color_space"]),
        }
    });
    let audio = streams
        .iter()
        .filter(|s| s["codec_type"] == "audio")
        .map(|s| Sound {
            codec: codec_name(s),
            sample_rate: number(&s["sample_rate"]),
            channels: number(&s["channels"]),
        })
        .collect();
    let format = &answer["format"];
    MediaInfo {
        duration_seconds: number(&format["duration"]).filter(|s: &f64| *s > 0.0),
        bitrate: number(&format["bit_rate"]),
        size_bytes: number(&format["size"]),
        video,
        audio,
    }
}

/// Everything the file states about itself. Fast, whatever its length.
pub fn read(probe: &Path, path: &Path, stop: &dyn Fn() -> bool) -> Result<MediaInfo, String> {
    let info = parse(&ask(probe, &["-show_format", "-show_streams"], path, stop)?);
    if info.video.is_none() && info.audio.is_empty() {
        return Err("There's no video or sound in this file".into());
    }
    Ok(info)
}

/// Fills in the number of frames when the file doesn't state it (MKV, WebM, GIF),
/// by going through the file without decoding it.
pub fn count_frames(probe: &Path, path: &Path, info: &mut MediaInfo, stop: &dyn Fn() -> bool) -> Result<(), String> {
    let Some(video) = info.video.as_mut().filter(|v| v.frames.is_none()) else { return Ok(()) };
    let args = ["-select_streams", "v:0", "-count_packets", "-show_entries", "stream=nb_read_packets"];
    let answer = ask(probe, &args, path, stop)?;
    video.frames = number(&answer["streams"][0]["nb_read_packets"]).filter(|n: &u64| *n > 0);
    Ok(())
}

/// 23.976, 29.97, 25: up to three decimals, without trailing zeros.
fn short(value: f64) -> String {
    let text = format!("{value:.3}");
    text.trim_end_matches('0').trim_end_matches('.').to_string()
}

fn timecode(seconds: f64) -> String {
    let ms = (seconds * 1000.0).round() as u64;
    format!("{:02}:{:02}:{:02}.{:03}", ms / 3_600_000, ms / 60_000 % 60, ms / 1000 % 60, ms % 1000)
}

/// 5394 as "5 394".
fn grouped(value: u64) -> String {
    let digits = value.to_string();
    let mut out = String::new();
    for (i, digit) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            out.push(' ');
        }
        out.push(digit);
    }
    out
}

impl MediaInfo {
    /// Label and value pairs for the wheel's panel.
    pub fn rows(&self, counting: bool) -> Vec<(&'static str, String)> {
        let mut rows = Vec::new();
        if let Some(v) = &self.video {
            let rate = match v.fps {
                Some(fps) if v.variable_frame_rate => format!("{} average, variable", short(fps)),
                Some(fps) => short(fps),
                None => "unknown".into(),
            };
            rows.push(("FPS", rate));
            let frames = match v.frames {
                Some(n) => grouped(n),
                None if counting => "counting…".into(),
                None => "unknown".into(),
            };
            rows.push(("FRAMES", frames));
        }
        if let Some(seconds) = self.duration_seconds {
            rows.push(("LENGTH", timecode(seconds)));
            rows.push(("SECONDS", format!("{seconds:.3}")));
        }
        if let Some(v) = &self.video {
            let profile = v.profile.as_ref().map(|p| format!(" {p}")).unwrap_or_default();
            rows.push(("CODEC", format!("{}{profile}", v.codec)));
            rows.push(("SIZE", format!("{} × {}", v.width, v.height)));
            let color: Vec<&str> = [&v.pixel_format, &v.color_space].into_iter().flatten().map(String::as_str).collect();
            if !color.is_empty() {
                rows.push(("COLOR", color.join(" ")));
            }
        }
        if let Some(rate) = self.bitrate {
            rows.push(("BITRATE", format!("{:.1} Mb/s", rate as f64 / 1_000_000.0)));
        }
        let sound = match self.audio.first() {
            None => "none".to_string(),
            Some(a) => {
                let mut parts = vec![a.codec.clone()];
                parts.extend(a.sample_rate.map(|hz| format!("{} kHz", short(hz as f64 / 1000.0))));
                parts.extend(a.channels.map(|n| match n {
                    1 => "mono".to_string(),
                    2 => "stereo".to_string(),
                    n => format!("{n} channels"),
                }));
                if self.audio.len() > 1 {
                    parts.push(format!("+{}", self.audio.len() - 1));
                }
                parts.join(" ")
            }
        };
        rows.push(("AUDIO", sound));
        rows
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn sample(average: &str, nominal: &str, order: &str) -> MediaInfo {
        parse(&json!({
            "streams": [
                { "codec_type": "video", "codec_name": "mjpeg", "disposition": { "attached_pic": 1 } },
                {
                    "codec_type": "video", "codec_name": "h264", "profile": "High", "width": 1920, "height": 1080,
                    "avg_frame_rate": average, "r_frame_rate": nominal, "nb_frames": "5394",
                    "pix_fmt": "yuv420p", "color_space": "bt709", "field_order": order
                },
                { "codec_type": "audio", "codec_name": "aac", "sample_rate": "48000", "channels": 2 }
            ],
            "format": { "duration": "179.9798", "bit_rate": "8200000", "size": "184000000" }
        }))
    }

    #[test]
    fn the_panel_lists_what_was_asked_for() {
        let rows = sample("30000/1001", "30000/1001", "progressive").rows(false);
        let value = |label: &str| rows.iter().find(|(l, _)| *l == label).unwrap().1.clone();
        assert_eq!(value("FPS"), "29.97");
        assert_eq!(value("FRAMES"), "5 394");
        assert_eq!(value("LENGTH"), "00:02:59.980");
        assert_eq!(value("SECONDS"), "179.980");
        assert_eq!(value("CODEC"), "H.264 High", "the cover picture isn't taken for the video");
        assert_eq!(value("SIZE"), "1920 × 1080");
        assert_eq!(value("BITRATE"), "8.2 Mb/s");
        assert_eq!(value("AUDIO"), "AAC 48 kHz stereo");
    }

    #[test]
    fn variable_frame_rate_is_told_apart_from_interlacing() {
        let variable = |a, n, order| sample(a, n, order).video.unwrap().variable_frame_rate;
        assert!(!variable("25/1", "25/1", "progressive"));
        assert!(variable("2977/100", "30/1", "progressive"));
        assert!(!variable("25/1", "50/1", "tt"), "interlaced: two fields a frame");
    }

    #[test]
    fn missing_facts_are_unknown_not_zero() {
        let info = parse(&json!({
            "streams": [{ "codec_type": "video", "codec_name": "vp9", "avg_frame_rate": "0/0", "r_frame_rate": "0/0" }],
            "format": {}
        }));
        let video = info.video.as_ref().unwrap();
        assert_eq!((video.fps, video.frames, &video.fps_exact), (None, None, &None));
        assert!(info.rows(true).contains(&("FRAMES", "counting…".to_string())));
        assert!(info.rows(false).contains(&("FRAMES", "unknown".to_string())));
        assert!(info.rows(false).contains(&("AUDIO", "none".to_string())));
    }

    #[test]
    fn numbers_read_well() {
        assert_eq!(short(24000.0 / 1001.0), "23.976");
        assert_eq!(short(25.0), "25");
        assert_eq!(timecode(3661.5), "01:01:01.500");
        assert_eq!(timecode(59.9996), "00:01:00.000", "rounding carries over");
        assert_eq!((grouped(12), grouped(1234567)), ("12".into(), "1 234 567".into()));
    }
}
