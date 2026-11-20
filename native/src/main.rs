// archive-rar Native Runtime Extension
//
// stdin から 1 行 1 JSON-RPC 2.0 リクエストを読み、stdout へ 1 行 1 レスポンスを返す
// （コアの extension.rs::NativeRuntime::call と対になるプロトコル。LSP 方式）。
//
// RAR の展開自体は自前実装せず、同じフォルダに同梱した公式 UnRAR フリーウェア
// （bin/windows/unrar.exe）をサブプロセスとして呼び出す（ffmpeg サイドカーと同じ方式）。
// UnRAR のライセンスは「他のソフトウェアパッケージ内に同梱して配布することを許可する」
// と明記されている（bin/windows/unrar-license.txt 参照）。

use serde_json::{json, Value};
use std::io::{self, BufRead, Write};
use std::sync::{Arc, Mutex};
use std::thread;
use std::path::{Path, PathBuf};
use std::process::Command;

fn main() {
    let stdin = io::stdin();
    // 応答の書き込みは 1 行単位で直列化する（複数スレッドから書くため）
    let stdout: Arc<Mutex<io::Stdout>> = Arc::new(Mutex::new(io::stdout()));

    // T118: リクエストごとにスレッドを立てて並列に処理する。コアは応答を `id` で対応付けるので
    // 順序は問わない（listEntries / readEntry は読み取り専用で共有状態を持たない）。
    // 同時リクエスト数はコア側のキュー並列数（サムネ 4 ワーカー等）で自然に抑えられる。
    let mut workers: Vec<thread::JoinHandle<()>> = Vec::new();

    for line in stdin.lock().lines() {
        let Ok(line) = line else { break };
        if line.trim().is_empty() {
            continue;
        }
        let req: Value = match serde_json::from_str(&line) {
            Ok(v) => v,
            Err(e) => {
                eprintln!("[archive-rar] JSON parse error: {e}");
                continue;
            }
        };

        let id = req.get("id").cloned().unwrap_or(Value::Null);
        let method = req.get("method").and_then(|m| m.as_str()).unwrap_or("").to_string();
        let params = req.get("params").cloned().unwrap_or(Value::Null);

        match method.as_str() {
            "initialize" => write_response(&stdout, &ok_response(id, json!({ "ok": true, "parallel": true }))),
            "shutdown" => {
                // 処理中のリクエストを待ってから応答して終了する
                for w in workers.drain(..) {
                    let _ = w.join();
                }
                write_response(&stdout, &ok_response(id, json!({ "ok": true })));
                break;
            }
            _ => {
                workers.retain(|w| !w.is_finished());
                let stdout = stdout.clone();
                workers.push(thread::spawn(move || {
                    let response = match method.as_str() {
                        "archive/listEntries" => match handle_list_entries(&params) {
                            Ok(v) => ok_response(id, v),
                            Err(e) => err_response(id, &e),
                        },
                        "archive/readEntry" => match handle_read_entry(&params) {
                            Ok(v) => ok_response(id, v),
                            Err(e) => err_response(id, &e),
                        },
                        other => err_response(id, &format!("未対応のメソッド: {other}")),
                    };
                    write_response(&stdout, &response);
                }));
            }
        }
    }
}

fn write_response(stdout: &Mutex<io::Stdout>, resp: &Value) {
    let mut line = serde_json::to_string(resp).unwrap_or_default();
    line.push('\n');
    let mut out = stdout.lock().unwrap_or_else(|e| e.into_inner());
    let _ = out.write_all(line.as_bytes());
    let _ = out.flush();
}

fn ok_response(id: Value, result: Value) -> Value {
    json!({ "jsonrpc": "2.0", "id": id, "result": result })
}

fn err_response(id: Value, message: &str) -> Value {
    json!({ "jsonrpc": "2.0", "id": id, "error": { "code": -32000, "message": message } })
}

/// 自分の実行ファイルと同じフォルダにある unrar.exe のパスを返す
fn unrar_path() -> Result<PathBuf, String> {
    let exe_dir = std::env::current_exe()
        .map_err(|e| e.to_string())?
        .parent()
        .ok_or("exe のディレクトリを解決できません")?
        .to_path_buf();
    let p = exe_dir.join("unrar.exe");
    if !p.exists() {
        return Err(format!("unrar.exe が見つかりません: {}", p.display()));
    }
    Ok(p)
}

// コアの archive::ArchiveEntry と同じ JSON 形状（entryPath/size/mediaType/hasImage/hasVideo）
#[derive(serde::Serialize)]
struct ArchiveEntryOut {
    #[serde(rename = "entryPath")]
    entry_path: String,
    size: i64,
    #[serde(rename = "mediaType")]
    media_type: String,
    #[serde(rename = "hasImage")]
    has_image: bool,
    #[serde(rename = "hasVideo")]
    has_video: bool,
}

const IMAGE_EXTS: &[&str] = &["jpg", "jpeg", "png", "gif", "webp", "bmp", "tiff"];
const VIDEO_EXTS: &[&str] = &["mp4", "mov", "avi", "mkv", "webm"];

fn classify(entry_path: &str) -> Option<&'static str> {
    let ext = Path::new(entry_path)
        .extension()
        .and_then(|e| e.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    if IMAGE_EXTS.contains(&ext.as_str()) {
        Some("image")
    } else if VIDEO_EXTS.contains(&ext.as_str()) {
        Some("video")
    } else {
        None
    }
}

/// `unrar l <path>` の出力（属性 / サイズ / 日付 / 時刻 / 名前 の列）をパースする。
/// 区切り線（"---" で始まる行）に挟まれた範囲だけがエントリ行。
/// 属性の先頭が 'd' のものはディレクトリなので除外する。
fn parse_unrar_list(output: &str) -> Vec<(String, i64)> {
    let mut in_table = false;
    let mut sep_count = 0;
    let mut out = Vec::new();

    for line in output.lines() {
        if line.trim_start().starts_with("---") {
            sep_count += 1;
            in_table = sep_count == 1; // 1本目の区切り線の後から表の中
            if sep_count >= 2 {
                break; // 2本目の区切り線で終了（末尾の合計行より前）
            }
            continue;
        }
        if !in_table {
            continue;
        }
        let cols: Vec<&str> = line.split_whitespace().collect();
        // 属性 / サイズ / 日付 / 時刻 / 名前(以降結合) の最低 5 トークン
        if cols.len() < 5 {
            continue;
        }
        let attrs = cols[0];
        if attrs.to_ascii_lowercase().starts_with('d') {
            continue; // ディレクトリ
        }
        let Ok(size) = cols[1].parse::<i64>() else { continue };
        // ファイル名は、属性/サイズ/日付/時刻の 4 トークンより後ろを元の行から切り出す。
        // トークンを空白 1 つで結合すると、名前の中の連続した空白が潰れて別の名前になり、その名前で `p` を頼むと
        // 見つからず失敗していた（実ライブラリで「ツノありっ！  第04巻」のような名前が実際にある）
        let Some(name) = rest_after_tokens(line, 4) else { continue };
        if name.is_empty() {
            continue;
        }
        out.push((name, size));
    }
    out
}

/// 行の先頭から空白で区切ったトークンを n 個飛ばし、その後ろ（間の空白も含めて元のまま。行末の空白だけ落とす）を返す
fn rest_after_tokens(line: &str, n: usize) -> Option<String> {
    let mut rest = line;
    for _ in 0..n {
        rest = rest.trim_start();
        let end = rest.find(char::is_whitespace)?;
        rest = &rest[end..];
    }
    Some(rest.trim_start().trim_end().to_string())
}

fn handle_list_entries(params: &Value) -> Result<Value, String> {
    let path = params.get("path").and_then(|v| v.as_str()).ok_or("path が必要です")?;
    let unrar = unrar_path()?;

    // -scfr: パイプへの出力を UTF-8 にする。付けないと Windows の unrar はシステムのコードページ（日本語なら Shift_JIS）で
    // 出すので、UTF-8 として読むと日本語の名前が化け、その名前で `p` を頼んでも見つからず失敗していた（exit 10）
    let output = Command::new(&unrar)
        .arg("l")
        .arg("-scfr")
        .arg(path)
        .output()
        .map_err(|e| format!("unrar 起動失敗: {e}"))?;
    if !output.status.success() {
        return Err(format!(
            "unrar l 失敗 (exit={:?}): {}",
            output.status.code(),
            String::from_utf8_lossy(&output.stderr)
        ));
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    let entries = parse_unrar_list(&stdout);

    let mut out = Vec::new();
    for (entry_path, size) in entries {
        if entry_path.starts_with("__MACOSX/") || entry_path.ends_with("/.DS_Store") || entry_path == ".DS_Store" {
            continue;
        }
        let Some(media_type) = classify(&entry_path) else { continue };
        out.push(ArchiveEntryOut {
            entry_path,
            size,
            media_type: media_type.to_string(),
            has_image: media_type == "image",
            has_video: media_type == "video",
        });
    }
    serde_json::to_value(out).map_err(|e| e.to_string())
}

fn handle_read_entry(params: &Value) -> Result<Value, String> {
    let path = params.get("path").and_then(|v| v.as_str()).ok_or("path が必要です")?;
    let entry_path = params.get("entryPath").and_then(|v| v.as_str()).ok_or("entryPath が必要です")?;
    let unrar = unrar_path()?;

    // p: 指定エントリの内容を標準出力へ。-inul でバナー等のメッセージを抑制する
    let output = Command::new(&unrar)
        .arg("p")
        .arg("-inul")
        .arg(path)
        .arg(entry_path)
        .output()
        .map_err(|e| format!("unrar 起動失敗: {e}"))?;
    if !output.status.success() {
        return Err(format!(
            "unrar p 失敗 (exit={:?}, entry={entry_path})",
            output.status.code()
        ));
    }

    use base64::Engine;
    let b64 = base64::engine::general_purpose::STANDARD.encode(&output.stdout);
    Ok(Value::String(b64))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_unrar_l_output_with_image_entries() {
        // 実際の `unrar l` 出力形式（画像ファイル・サブフォルダ入り想定）
        let output = "\n\
UNRAR 7.23 x64 freeware      Copyright (c) 1993-2026 Alexander Roshal\n\
\n\
Archive: C:\\test\\manga.cbr\n\
Details: RAR 5\n\
\n\
 Attributes       Size     Date    Time   Name\n\
----------- ----------  ---------- -----  ----\n\
 -rw-r--r--     102400  2026-01-01 12:00  page001.jpg\n\
 -rw-r--r--     204800  2026-01-01 12:00  page002.jpg\n\
 drwxr-xr-x          0  2026-01-01 12:00  subdir\n\
 -rw-r--r--       1024  2026-01-01 12:00  info.txt\n\
----------- ----------  ---------- -----  ----\n\
                308224                    4\n";

        let entries = parse_unrar_list(output);
        assert_eq!(
            entries,
            vec![
                ("page001.jpg".to_string(), 102400),
                ("page002.jpg".to_string(), 204800),
                ("info.txt".to_string(), 1024),
            ],
            "ディレクトリ(subdir)は除外され、ファイル名・サイズが正しく取れること"
        );
    }

    #[test]
    fn keeps_consecutive_spaces_in_names() {
        // 名前の中の連続した空白は、そのまま残す（潰すと別の名前になり、その名前で読めない）
        let output = concat!(
            " Attributes       Size     Date    Time   Name\n",
            "----------- ----------  ---------- -----  ----\n",
            " ..A....        1024  2011-11-26 03:59  dir  two/page 001.jpg\n",
            "----------- ----------  ---------- -----  ----\n",
        );
        assert_eq!(parse_unrar_list(output), vec![("dir  two/page 001.jpg".to_string(), 1024)]);
    }

    #[test]
    fn classify_recognizes_image_and_video_extensions() {
        assert_eq!(classify("page001.jpg"), Some("image"));
        assert_eq!(classify("page001.JPG"), Some("image"));
        assert_eq!(classify("clip.mp4"), Some("video"));
        assert_eq!(classify("info.txt"), None);
        assert_eq!(classify("noext"), None);
    }
}
