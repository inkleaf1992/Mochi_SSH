//! 终端会话录制（asciicast v2 JSONL）与回放解析。
use anyhow::{bail, Context, Result};
use serde_json::{json, Value};
use std::{
    fs::{self, File},
    io::{BufWriter, Write},
    path::Path,
    time::{Instant, SystemTime, UNIX_EPOCH},
};

pub const MAX_RECORDING_BYTES: u64 = 100 * 1024 * 1024;
const MAX_REPLAY_EVENTS: usize = 200_000;

/// 把一个会话的终端输出写成 asciicast v2 文件。
pub struct Recorder {
    writer: BufWriter<File>,
    started: Instant,
    written: u64,
}

impl Recorder {
    pub fn create(path: &Path, width: u32, height: u32, title: &str) -> Result<Self> {
        let file = File::create(path).context("无法创建录制文件")?;
        let mut writer = BufWriter::new(file);
        let timestamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|duration| duration.as_secs())
            .unwrap_or(0);
        let header = json!({
            "version": 2,
            "width": width,
            "height": height,
            "timestamp": timestamp,
            "title": title,
            "env": {"TERM": "xterm-256color"}
        });
        let mut line = serde_json::to_string(&header)?;
        line.push('\n');
        writer.write_all(line.as_bytes())?;
        writer.flush()?;
        Ok(Self {
            writer,
            started: Instant::now(),
            written: line.len() as u64,
        })
    }

    /// 追加一段输出；返回 false 表示已达大小上限或写入失败，应停止录制。
    pub fn output(&mut self, text: &str) -> bool {
        if text.is_empty() {
            return true;
        }
        let seconds = (self.started.elapsed().as_secs_f64() * 1000.0).round() / 1000.0;
        let Ok(mut line) = serde_json::to_string(&json!([seconds, "o", text])) else {
            return false;
        };
        line.push('\n');
        if self.written + line.len() as u64 > MAX_RECORDING_BYTES {
            return false;
        }
        if self.writer.write_all(line.as_bytes()).is_err() {
            return false;
        }
        self.written += line.len() as u64;
        true
    }

    pub fn flush(&mut self) {
        let _ = self.writer.flush();
    }
}

/// 录制目录中的文件列表（只接受普通 `.cast` 文件名）。
pub fn list(dir: &Path) -> Vec<Value> {
    let Ok(entries) = fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut files: Vec<Value> = entries
        .flatten()
        .filter_map(|entry| {
            let path = entry.path();
            if path.extension().and_then(|ext| ext.to_str()) != Some("cast") {
                return None;
            }
            let name = path.file_name()?.to_str()?.to_owned();
            let metadata = entry.metadata().ok()?;
            let modified = metadata
                .modified()
                .ok()
                .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
                .map(|duration| duration.as_secs())
                .unwrap_or(0);
            Some(json!({"name": name, "size": metadata.len(), "modified": modified}))
        })
        .collect();
    files.sort_by(|a, b| b["modified"].as_u64().cmp(&a["modified"].as_u64()));
    files.truncate(100);
    files
}

/// 录制文件名校验：仅允许录制目录下的 `.cast` 文件。
pub fn valid_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 200
        && name.ends_with(".cast")
        && !name.contains(['/', '\\', '\0'])
        && !name.contains("..")
}

/// 解析 asciicast v2 文本为 `{header, events}`。
pub fn parse(text: &str) -> Result<Value> {
    let mut lines = text.lines();
    let header_line = lines.next().context("录制文件为空")?;
    let header: Value = serde_json::from_str(header_line).context("录制文件头无效")?;
    if header["version"] != 2 {
        bail!("不支持的录制格式");
    }
    let mut events = Vec::new();
    for line in lines {
        if line.trim().is_empty() {
            continue;
        }
        let Ok(event) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        let Some(parts) = event.as_array() else {
            continue;
        };
        if parts.len() < 3 {
            continue;
        }
        let (Some(time), Some(kind), Some(data)) = (
            parts[0].as_f64(),
            parts[1].as_str(),
            parts[2].as_str(),
        ) else {
            continue;
        };
        if !matches!(kind, "o" | "i") {
            continue;
        }
        events.push(json!([time.max(0.0), kind, data]));
        if events.len() >= MAX_REPLAY_EVENTS {
            break;
        }
    }
    Ok(json!({"header": header, "events": events}))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn records_and_parses_asciicast_v2() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("demo.cast");
        let mut recorder = Recorder::create(&path, 100, 30, "demo").unwrap();
        assert!(recorder.output("hello\r\n"));
        assert!(recorder.output("你好\n"));
        recorder.flush();
        drop(recorder);
        let text = fs::read_to_string(&path).unwrap();
        let parsed = parse(&text).unwrap();
        assert_eq!(parsed["header"]["version"], 2);
        assert_eq!(parsed["header"]["width"], 100);
        assert_eq!(parsed["events"].as_array().unwrap().len(), 2);
        assert_eq!(parsed["events"][1][1], "o");
        assert_eq!(parsed["events"][1][2], "你好\n");
        let listed = list(dir.path());
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0]["name"], "demo.cast");
        assert!(valid_name("demo.cast"));
        assert!(!valid_name("../demo.cast"));
        assert!(!valid_name("demo.txt"));
    }

    #[test]
    fn rejects_bad_recordings_and_skips_malformed_events() {
        assert!(parse("").is_err());
        assert!(parse("{\"version\":1}").is_err());
        let parsed = parse("{\"version\":2,\"width\":80,\"height\":24}\n[0.5,\"o\",\"ok\"]\nbad json\n[1,\"r\",\"120x40\"]\n").unwrap();
        let events = parsed["events"].as_array().unwrap();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0][2], "ok");
        let bounded = parse(&format!("{{\"version\":2}}\n[5000.0,\"o\",\"late\"]")).unwrap();
        assert_eq!(bounded["events"][0][0], 5000.0);
    }
}
