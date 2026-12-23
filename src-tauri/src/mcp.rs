//! Corolla as an MCP server: `corolla --mcp` lets an AI assistant convert files
//! with the same engines as the wheel. It talks JSON-RPC over stdin and stdout
//! with whoever started it, opens no network port, and needs no running app.

use crate::engines::{self, inspect, Done, Job, Quality, Reporter, Tools};
use crate::formats;
use crate::tools::{Action, Op};
use serde_json::{json, Map, Value};
use std::collections::HashMap;
use std::io::{BufRead, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

/// Newest first. A client asking for another version is answered with the newest.
const PROTOCOLS: [&str; 4] = ["2025-11-25", "2025-06-18", "2025-03-26", "2024-11-05"];

const INSTRUCTIONS: &str = "Converts, compresses and resizes files on this computer, offline. \
Results are written next to the source file. Originals are never changed and nothing is overwritten: \
name clashes become `name (1).ext`, so use the output paths returned. Paths must be absolute. \
Call file_options first if unsure what a file can become.";

type Running = Arc<Mutex<HashMap<String, Arc<AtomicBool>>>>;

/// Serves requests until `input` closes, then stops whatever is still running.
pub fn serve<W: Write + Send + 'static>(input: impl BufRead, output: W, tools: Tools) {
    let tools = Arc::new(tools);
    let output = Arc::new(Mutex::new(output));
    let running: Running = Arc::default();
    let mut calls = Vec::new();
    for line in input.lines().map_while(Result::ok) {
        if line.trim().is_empty() {
            continue;
        }
        let Ok(message) = serde_json::from_str::<Value>(&line) else {
            send(&output, &failure(&Value::Null, -32700, "Not valid JSON"));
            continue;
        };
        let id = message.get("id").cloned();
        let params = message["params"].clone();
        let Some(method) = message["method"].as_str() else {
            // An answer to a request: this server never sends any.
            if message.get("result").is_none() && message.get("error").is_none() {
                send(&output, &failure(&id.unwrap_or(Value::Null), -32600, "Not a JSON-RPC request"));
            }
            continue;
        };
        let Some(id) = id else {
            if method == "notifications/cancelled" {
                if let Some(cancel) = running.lock().unwrap().get(&params["requestId"].to_string()) {
                    cancel.store(true, Ordering::SeqCst);
                }
            }
            continue;
        };
        match method {
            "initialize" => send(&output, &success(&id, initialize(&params))),
            "ping" => send(&output, &success(&id, json!({}))),
            "tools/list" => send(&output, &success(&id, json!({ "tools": tool_list() }))),
            "tools/call" => {
                // On its own thread, so a cancellation can be read meanwhile.
                let cancel = Arc::new(AtomicBool::new(false));
                running.lock().unwrap().insert(id.to_string(), cancel.clone());
                let (tools, output, running) = (tools.clone(), output.clone(), running.clone());
                calls.retain(|call: &std::thread::JoinHandle<()>| !call.is_finished());
                calls.push(std::thread::spawn(move || {
                    let token = params["_meta"]["progressToken"].clone();
                    let progress = |done: f64, total: usize| {
                        if !token.is_null() {
                            let params = json!({ "progressToken": token, "progress": done, "total": total });
                            send(&output, &json!({ "jsonrpc": "2.0", "method": "notifications/progress", "params": params }));
                        }
                    };
                    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        call(&tools, &params, &cancel, &progress)
                    }))
                    .unwrap_or_else(|_| Err("Corolla crashed on this request".into()));
                    running.lock().unwrap().remove(&id.to_string());
                    // The protocol wants no answer to a cancelled request.
                    if !cancel.load(Ordering::SeqCst) {
                        send(&output, &success(&id, tool_result(result)));
                    }
                }));
            }
            _ => send(&output, &failure(&id, -32601, &format!("Unknown method {method}"))),
        }
    }
    for cancel in running.lock().unwrap().values() {
        cancel.store(true, Ordering::SeqCst);
    }
    for call in calls {
        let _ = call.join();
    }
}

fn send(output: &Mutex<impl Write>, message: &Value) {
    let mut output = output.lock().unwrap();
    let _ = writeln!(output, "{message}");
    let _ = output.flush();
}

fn success(id: &Value, result: Value) -> Value {
    json!({ "jsonrpc": "2.0", "id": id, "result": result })
}

fn failure(id: &Value, code: i32, message: &str) -> Value {
    json!({ "jsonrpc": "2.0", "id": id, "error": { "code": code, "message": message } })
}

fn initialize(params: &Value) -> Value {
    let asked = params["protocolVersion"].as_str().unwrap_or_default();
    let version = PROTOCOLS.iter().find(|p| **p == asked).unwrap_or(&PROTOCOLS[0]);
    json!({
        "protocolVersion": version,
        "capabilities": { "tools": {} },
        "serverInfo": { "name": "corolla", "title": "Corolla", "version": env!("CARGO_PKG_VERSION") },
        "instructions": INSTRUCTIONS,
    })
}

/// A failed call is still an answer, marked as an error, so the assistant can read why.
fn tool_result(result: Result<Value, String>) -> Value {
    match result {
        Ok(value) => json!({
            "content": [{ "type": "text", "text": value.to_string() }],
            "structuredContent": value,
            // Only when nothing worked: a partly failed batch still has results to use.
            "isError": value["failed"].as_array().is_some_and(|f| !f.is_empty())
                && value["done"].as_array().is_some_and(Vec::is_empty),
        }),
        Err(error) => json!({ "content": [{ "type": "text", "text": error }], "isError": true }),
    }
}

fn tool_list() -> Value {
    let paths = json!({
        "type": "array", "items": { "type": "string" }, "minItems": 1,
        "description": "Absolute paths of the files",
    });
    let path = json!({ "type": "string", "description": "Absolute path of the file" });
    let tool = |name: &str, title: &str, description: &str, reads: bool, properties: Value, required: &[&str]| {
        json!({
            "name": name,
            "title": title,
            "description": description,
            "inputSchema": { "type": "object", "properties": properties, "required": required },
            "annotations": { "readOnlyHint": reads, "destructiveHint": false, "openWorldHint": false },
        })
    };
    json!([
        tool("file_options", "What a file can become",
            "Says what a file can be converted to on this computer, and whether it can be compressed or resized.",
            true, json!({ "path": path }), &["path"]),
        tool("convert_files", "Convert files",
            "Converts images, video, audio, PDF, 3D models (including STEP input), fonts, subtitles, text and archives to another format.",
            false, json!({
                "paths": paths,
                "to": { "type": "string", "description": "Target format, such as jpg, mp4, pdf, glb, woff2 or ico" },
                "quality": { "type": "string", "enum": ["high", "balanced", "small"], "description": "Default balanced" },
            }), &["paths", "to"]),
        tool("compress_files", "Compress files",
            "Makes images, PDFs and videos smaller in the same format. A file that wouldn't get smaller is left out of the results.",
            false, json!({
                "paths": paths,
                "quality": { "type": "integer", "minimum": 1, "maximum": 100, "description": "Default 70" },
                "longest_side": { "type": "integer", "minimum": 16, "maximum": 65535, "description": "Also limit the longest side to this many pixels" },
            }), &["paths"]),
        tool("resize_images", "Resize images",
            "Shrinks images, keeping format and shape. Give either divide_by or longest_side.",
            false, json!({
                "paths": paths,
                "divide_by": { "type": "integer", "minimum": 2, "maximum": 64, "description": "2 makes them half as wide and high" },
                "longest_side": { "type": "integer", "minimum": 16, "maximum": 65535, "description": "In pixels; never enlarges" },
            }), &["paths"]),
        tool("combine_images_into_pdf", "Combine images into one PDF",
            "Makes one PDF with a page per image, in natural filename order, named after the images' folder.",
            false, json!({ "paths": paths }), &["paths"]),
        tool("video_info", "Video properties",
            "Reads a video's or sound's codec, frame rate, exact number of frames, exact length, resolution, bitrate and audio tracks.",
            true, json!({ "path": path }), &["path"]),
    ])
}

fn file_from(value: &Value) -> Result<PathBuf, String> {
    let path = PathBuf::from(value.as_str().ok_or("Each path must be text")?);
    if !path.is_absolute() {
        return Err(format!("{} isn't an absolute path", path.display()));
    }
    if !path.is_file() {
        return Err(format!("{} isn't a file, or doesn't exist", path.display()));
    }
    Ok(path)
}

fn files_from(arguments: &Value) -> Result<Vec<PathBuf>, String> {
    let list = arguments["paths"].as_array().filter(|l| !l.is_empty()).ok_or("`paths` must list at least one file")?;
    list.iter().map(file_from).collect()
}

/// A whole number within limits, or None if it wasn't given.
fn number(arguments: &Value, name: &str, from: u32, to: u32) -> Result<Option<u32>, String> {
    match &arguments[name] {
        Value::Null => Ok(None),
        value => value
            .as_u64()
            .and_then(|n| u32::try_from(n).ok())
            .filter(|n| (from..=to).contains(n))
            .map(Some)
            .ok_or_else(|| format!("`{name}` must be a whole number from {from} to {to}")),
    }
}

fn process(op: Op, name: &str) -> Action {
    Action::Process { op, label: name.to_uppercase(), suffix: format!("_{name}") }
}

type Progress<'a> = &'a (dyn Fn(f64, usize) + Sync);

fn call(tools: &Tools, params: &Value, cancel: &AtomicBool, progress: Progress) -> Result<Value, String> {
    let arguments = &params["arguments"];
    let quality = Quality::Balanced;
    match params["name"].as_str().unwrap_or_default() {
        "file_options" => options(tools, &file_from(&arguments["path"])?),
        "video_info" => {
            let path = file_from(&arguments["path"])?;
            let probe = inspect::ffprobe(tools).ok_or("FFmpeg's ffprobe isn't installed")?;
            let stop = || cancel.load(Ordering::SeqCst);
            let mut info = inspect::read(&probe, &path, &stop)?;
            inspect::count_frames(&probe, &path, &mut info, &stop)?;
            serde_json::to_value(info).map_err(|e| e.to_string())
        }
        "convert_files" => {
            let files = files_from(arguments)?;
            let to = arguments["to"].as_str().ok_or("`to` must name a format")?;
            let to = formats::canonical(to).ok_or_else(|| format!("Corolla doesn't know the format {to}"))?;
            let quality = match &arguments["quality"] {
                Value::Null => Quality::Balanced,
                value => match value.as_str() {
                    Some("high") => Quality::High,
                    Some("balanced") => Quality::Balanced,
                    Some("small") => Quality::Small,
                    _ => return Err("`quality` must be high, balanced or small".into()),
                },
            };
            Ok(run_each(tools, files, &Action::Convert(to), quality, cancel, progress))
        }
        "compress_files" => {
            let files = files_from(arguments)?;
            let strength = number(arguments, "quality", 1, 100)?.unwrap_or(70) as u8;
            let max_edge = number(arguments, "longest_side", 16, 65_535)?;
            let action = process(Op::Compress { quality: strength, max_edge }, "cmprss");
            Ok(run_each(tools, files, &action, quality, cancel, progress))
        }
        "resize_images" => {
            let files = files_from(arguments)?;
            let by = number(arguments, "divide_by", 2, 64)?;
            let edge = number(arguments, "longest_side", 16, 65_535)?;
            let action = match (by, edge) {
                (Some(by), None) => process(Op::ResizeDivide { by }, &format!("rsz{by}")),
                (None, Some(edge)) => process(Op::ResizeEdge { edge }, &format!("rsz{edge}")),
                _ => return Err("Give either `divide_by` or `longest_side`".into()),
            };
            Ok(run_each(tools, files, &action, quality, cancel, progress))
        }
        "combine_images_into_pdf" => {
            let files = files_from(arguments)?;
            if let Some(other) = files.iter().find(|f| family(f) != Some("image")) {
                return Err(format!("{} isn't an image", other.display()));
            }
            let total = files.len();
            let first = files[0].clone();
            let fraction = AtomicU32::new(0);
            let notify = || progress(f64::from(fraction.load(Ordering::Relaxed)) / 1000.0 * total as f64, total);
            let reporter = Reporter { fraction: &fraction, notify: &notify };
            let job = Job { sources: files, action: Action::CombinePdf };
            Ok(match engines::convert(&job, tools, quality, cancel, &reporter) {
                Ok(Done::Output { path, skipped }) => json!({
                    "done": [{ "output": path }],
                    "failed": skipped.iter().map(|(s, e)| json!({ "source": s, "error": e })).collect::<Vec<_>>(),
                }),
                Ok(Done::NotSmaller) => json!({ "done": [], "failed": [] }),
                Err(error) => json!({ "done": [], "failed": [{ "source": first, "error": error }] }),
            })
        }
        other => Err(format!("There's no tool called {other}")),
    }
}

fn family(path: &Path) -> Option<&'static str> {
    formats::matrix().formats.get(&formats::format_of(path)?).map(|f| f.family.as_str())
}

fn targets(tools: &Tools, from: &str) -> Vec<&'static str> {
    let Some(format) = formats::matrix().formats.get(from) else { return Vec::new() };
    format.targets.iter().map(String::as_str).filter(|to| engines::can_convert(tools, from, to)).collect()
}

fn options(tools: &Tools, path: &Path) -> Result<Value, String> {
    let from = formats::format_of(path).ok_or("Corolla doesn't handle this kind of file")?;
    Ok(json!({
        "format": from,
        "can_become": targets(tools, &from),
        "can_compress": engines::can_process(tools, &from, &Op::Compress { quality: 70, max_edge: None }),
        "can_resize": engines::can_process(tools, &from, &Op::ResizeDivide { by: 2 }),
    }))
}

/// Err is why a file failed; Ok(None) means there was nothing to do.
type FileResult = Result<Option<PathBuf>, String>;

fn run_one(
    tools: &Tools,
    source: &Path,
    action: &Action,
    quality: Quality,
    cancel: &AtomicBool,
    reporter: &Reporter,
) -> FileResult {
    if let Action::Convert(to) = action {
        let from = formats::format_of(source).ok_or("Corolla doesn't handle this kind of file")?;
        if from == *to {
            return Ok(None);
        }
        let possible = targets(tools, &from);
        if !possible.contains(&to.as_str()) {
            return Err(format!("{from} can't become {to} here. It can become: {}", possible.join(", ")));
        }
    }
    let job = Job::one(source.to_path_buf(), action.clone());
    match engines::convert(&job, tools, quality, cancel, reporter)? {
        Done::Output { path, .. } => Ok(Some(path)),
        Done::NotSmaller => Ok(None),
    }
}

/// Every file, several at a time. One that fails never stops the others.
fn run_each(
    tools: &Tools,
    files: Vec<PathBuf>,
    action: &Action,
    quality: Quality,
    cancel: &AtomicBool,
    progress: Progress,
) -> Value {
    let total = files.len();
    let fractions: Vec<AtomicU32> = files.iter().map(|_| AtomicU32::new(0)).collect();
    // Held while sending, so progress can only go up.
    let reported = Mutex::new(0u32);
    let notify = || {
        let mut highest = reported.lock().unwrap();
        let sum: u32 = fractions.iter().map(|f| f.load(Ordering::Relaxed)).sum();
        if sum > *highest {
            *highest = sum;
            progress(f64::from(sum) / 1000.0, total);
        }
    };
    let results: Vec<Mutex<Option<FileResult>>> = files.iter().map(|_| Mutex::new(None)).collect();
    let next = AtomicUsize::new(0);
    let workers = std::thread::available_parallelism().map_or(1, |n| n.get().saturating_sub(1)).clamp(1, 8);
    std::thread::scope(|scope| {
        for _ in 0..workers.min(total) {
            scope.spawn(|| loop {
                let i = next.fetch_add(1, Ordering::SeqCst);
                let Some(source) = files.get(i) else { break };
                let reporter = Reporter { fraction: &fractions[i], notify: &notify };
                let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    run_one(tools, source, action, quality, cancel, &reporter)
                }))
                .unwrap_or_else(|_| Err("The converter crashed on this file".into()));
                *results[i].lock().unwrap() = Some(result);
                fractions[i].store(1000, Ordering::Relaxed);
                notify();
            });
        }
    });
    let (mut done, mut unchanged, mut failed) = (Vec::new(), Vec::new(), Vec::new());
    for (source, result) in files.iter().zip(results) {
        match result.into_inner().unwrap() {
            Some(Ok(Some(output))) => done.push(json!({ "source": source, "output": output })),
            Some(Err(error)) => failed.push(json!({ "source": source, "error": error })),
            _ => unchanged.push(source),
        }
    }
    let mut answer = Map::new();
    answer.insert("done".into(), json!(done));
    answer.insert("failed".into(), json!(failed));
    if !unchanged.is_empty() {
        let why = if matches!(action, Action::Convert(_)) { "already_in_that_format" } else { "already_small" };
        answer.insert(why.into(), json!(unchanged));
    }
    Value::Object(answer)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engines::WorkDir;
    use std::io::Cursor;

    /// Collects what the server writes.
    #[derive(Clone, Default)]
    struct Sink(Arc<Mutex<Vec<u8>>>);

    impl Write for Sink {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(bytes);
            Ok(bytes.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    /// Feeds lines, keeping the input open until every request has its answer.
    struct Patient {
        lines: Cursor<Vec<u8>>,
        sink: Sink,
        answers: usize,
    }

    impl std::io::Read for Patient {
        fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
            let n = std::io::Read::read(&mut self.lines, buffer)?;
            if n == 0 {
                for _ in 0..500 {
                    if String::from_utf8_lossy(&self.sink.0.lock().unwrap()).matches("\"id\"").count() >= self.answers {
                        break;
                    }
                    std::thread::sleep(std::time::Duration::from_millis(20));
                }
            }
            Ok(n)
        }
    }

    fn talk(lines: &[String], answers: usize) -> Vec<Value> {
        let sink = Sink::default();
        let input = Patient { lines: Cursor::new(lines.join("\n").into_bytes()), sink: sink.clone(), answers };
        serve(std::io::BufReader::new(input), sink.clone(), Tools::default());
        let bytes = sink.0.lock().unwrap().clone();
        String::from_utf8(bytes).unwrap().lines().map(|l| serde_json::from_str(l).unwrap()).collect()
    }

    fn request(id: u32, method: &str, params: Value) -> String {
        json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params }).to_string()
    }

    fn ask(name: &str, arguments: Value) -> Value {
        let line = request(1, "tools/call", json!({ "name": name, "arguments": arguments }));
        talk(&[line], 1).remove(0)["result"].clone()
    }

    #[test]
    fn it_introduces_itself_and_lists_its_tools() {
        let answers = talk(
            &[
                request(1, "initialize", json!({ "protocolVersion": "2025-06-18" })),
                json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }).to_string(),
                request(2, "tools/list", json!({})),
                request(3, "ping", json!({})),
                request(4, "resources/list", json!({})),
                "not json".into(),
            ],
            5,
        );
        assert_eq!(answers.len(), 5, "a notification gets no answer");
        assert_eq!(answers[0]["result"]["protocolVersion"], "2025-06-18");
        assert_eq!(answers[0]["result"]["serverInfo"]["name"], "corolla");
        assert_eq!(answers[1]["result"]["tools"].as_array().unwrap().len(), 6);
        assert_eq!(answers[2]["result"], json!({}));
        assert_eq!(answers[3]["error"]["code"], -32601);
        assert_eq!(answers[4]["error"]["code"], -32700);
    }

    #[test]
    fn an_unknown_protocol_version_gets_the_newest() {
        assert_eq!(initialize(&json!({ "protocolVersion": "1999-01-01" }))["protocolVersion"], PROTOCOLS[0]);
    }

    #[test]
    fn a_batch_converts_and_reports_each_file() {
        let dir = WorkDir::new().unwrap();
        let file = |name: &str, text: &str| {
            let path = dir.0.join(name);
            std::fs::write(&path, text).unwrap();
            path
        };
        let good = file("a.srt", "1\n00:00:01,000 --> 00:00:02,000\nHello\n");
        let broken = file("b.srt", "not subtitles");
        let same = file("c.vtt", "WEBVTT\n\n00:01.000 --> 00:02.000\nHello\n");
        let line = json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": {
            "name": "convert_files",
            "arguments": { "paths": [good, broken, same], "to": ".VTT" },
            "_meta": { "progressToken": "p" },
        }});
        let answers = talk(&[line.to_string()], 1);
        let steps: Vec<f64> = answers.iter().filter_map(|a| a["params"]["progress"].as_f64()).collect();
        assert!(steps.windows(2).all(|w| w[0] < w[1]) && steps.last() == Some(&3.0), "{steps:?}");
        let result = &answers.last().unwrap()["result"];
        assert_eq!(result["isError"], false, "partly failed, but there are results");
        let facts = &result["structuredContent"];
        assert_eq!(facts["done"][0]["output"], json!(dir.0.join("a.vtt")));
        assert_eq!(facts["failed"][0]["source"], json!(broken));
        assert_eq!(facts["already_in_that_format"], json!([same]));
        assert!(dir.0.join("a.vtt").is_file() && !dir.0.join("b.vtt").exists());
    }

    #[test]
    fn bad_requests_are_explained() {
        let dir = WorkDir::new().unwrap();
        let text = dir.0.join("note.txt");
        std::fs::write(&text, "hello").unwrap();
        let cases = [
            ("convert_files", json!({ "paths": ["note.txt"], "to": "pdf" }), "absolute"),
            ("convert_files", json!({ "paths": [dir.0.join("gone.txt")], "to": "pdf" }), "doesn't exist"),
            ("convert_files", json!({ "paths": [], "to": "pdf" }), "at least one"),
            ("convert_files", json!({ "paths": [text], "to": "banana" }), "banana"),
            ("convert_files", json!({ "paths": [text], "to": "mp4" }), "can't become"),
            ("compress_files", json!({ "paths": [text], "quality": 300 }), "1 to 100"),
            ("resize_images", json!({ "paths": [text] }), "either"),
            ("combine_images_into_pdf", json!({ "paths": [text] }), "isn't an image"),
            ("format_disk", json!({}), "no tool"),
        ];
        for (name, arguments, expected) in cases {
            let result = ask(name, arguments);
            assert_eq!(result["isError"], true, "{name}");
            let said = result["content"][0]["text"].as_str().unwrap();
            assert!(said.contains(expected), "{name}: {said}");
        }
    }

    #[test]
    fn options_only_list_what_this_computer_can_do() {
        let dir = WorkDir::new().unwrap();
        let png = dir.0.join("p.png");
        std::fs::write(&png, "x").unwrap();
        let facts = ask("file_options", json!({ "path": png }))["structuredContent"].clone();
        assert_eq!(facts["can_become"], json!(["docx"]), "no engines here");
        assert_eq!(facts["can_compress"], false);
    }
}
