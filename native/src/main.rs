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

const IMAGE_EXTS: &[&str] = &["jpg", "jpeg", "png", "gif", "webp", "bmp", "tiff", "avif"];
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
/// 分割された書庫を `-v` で読むと巻ごとに表が並ぶので、区切り線のたびに表の中 / 外を切り替えてすべての表を読み、
/// 巻をまたぐファイル（両方の表に出る）は 1 つにまとめる（T243）
#[cfg(test)]
fn parse_unrar_list(output: &str) -> Vec<(String, i64)> {
    parse_unrar_list_ex(output).0
}

/// [`parse_unrar_list`] と同じ読み方で、パスワードの掛かったファイルの数も返す（T256）。
/// 名前を隠していない暗号化の書庫では、`unrar l` はパスワードの掛かったファイルの行の先頭に `*` を付ける
/// （`*   ..A....  760981  2011-06-04 15:33  dir\001.jpg`）。そういう行は読めないので一覧に入れず、数だけ数える
fn parse_unrar_list_ex(output: &str) -> (Vec<(String, i64)>, usize) {
    let mut encrypted = 0usize;
    let mut in_table = false;
    // 直前の行が表の見出し（Attributes … Name）か。書庫のコメントにも「----」の行があり、どの「---」でも表を開け閉めすると
    // コメントの中で表が始まったことになり、本物の表を表の外として読み飛ばしていた（T254。-c- でコメントは出さないが、念のため）
    let mut after_header = false;
    let mut out: Vec<(String, i64)> = Vec::new();
    let mut seen: std::collections::HashMap<String, usize> = std::collections::HashMap::new();

    for line in output.lines() {
        if line.trim_start().starts_with("---") {
            // 表は見出しの下と合計の上の区切り線に挟まれている（-v では巻ごとに表が出る）
            if in_table {
                in_table = false;
            } else if after_header {
                in_table = true;
            }
            after_header = false;
            continue;
        }
        let trimmed = line.trim();
        after_header = !in_table && trimmed.starts_with("Attributes") && trimmed.ends_with("Name");
        if !in_table {
            continue;
        }
        let cols: Vec<&str> = line.split_whitespace().collect();
        // 属性 / サイズ / 日付 / 時刻 / 名前(以降結合) の最低 5 トークン
        if cols.len() < 5 {
            continue;
        }
        if cols[0] == "*" {
            encrypted += 1;
            continue;
        }
        let attrs = cols[0];
        // フォルダ: Unix の形（drwxr-xr-x）は先頭が d、Windows の形（...D...）は D を含む。
        // Windows の形のフォルダの行を読み飛ばしていなかった（一覧には出ないが、空かどうかの判断を誤っていた。T256）
        if attrs.starts_with('d') || attrs.contains('D') {
            continue;
        }
        let Ok(size) = cols[1].parse::<i64>() else { continue };
        // ファイル名は、属性/サイズ/日付/時刻の 4 トークンより後ろを元の行から切り出す。
        // トークンを空白 1 つで結合すると、名前の中の連続した空白が潰れて別の名前になり、その名前で `p` を頼むと
        // 見つからず失敗していた（実ライブラリで「ツノありっ！  第04巻」のような名前が実際にある）
        let Some(name) = rest_after_tokens(line, 4) else { continue };
        if name.is_empty() {
            continue;
        }
        match seen.get(&name) {
            // 巻をまたぐファイル: 大きいほうの大きさを残す
            Some(&i) => out[i].1 = out[i].1.max(size),
            None => {
                seen.insert(name.clone(), out.len());
                out.push((name, size));
            }
        }
    }
    (out, encrypted)
}

/// 分割された書庫の 2 つ目以降（`<名前>.part2.rar` など）なら、同じフォルダの 1 つ目の巻（`.part1.rar`。桁数は同じ）を返す（T243）。
/// 2 つ目以降は 1 つ目の続きなので単独では読めない（`Unexpected end of archive`）。1 つ目が無ければ None（そのまま読む）
fn first_volume(path: &str) -> Option<String> {
    let first = first_volume_name(path)?;
    if Path::new(&first).exists() {
        Some(first)
    } else {
        None
    }
}

/// 2 つ目以降の巻の名前から、1 つ目の巻の名前を作る（ファイルがあるかは見ない）
fn first_volume_name(path: &str) -> Option<String> {
    let lower = path.to_ascii_lowercase();
    if !lower.ends_with(".rar") {
        return None;
    }
    let stem_end = path.len() - 4;
    let idx = lower[..stem_end].rfind(".part")?;
    let digits = &path[idx + 5..stem_end];
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let n: u64 = digits.parse().ok()?;
    if n <= 1 {
        return None;
    }
    Some(format!("{}{:0width$}{}", &path[..idx + 5], 1, &path[stem_end..], width = digits.len()))
}

/// 読む書庫: 分割された書庫の 2 つ目以降なら 1 つ目の巻（unrar は 1 つ目から続きの巻を順に読む）
fn volume_path(path: &str) -> String {
    first_volume(path).unwrap_or_else(|| path.to_string())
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

/// パスワード付きの書庫のときに返すエラー。本体はこの語で「パスワード付き」と見分ける（T256。zip・7z も同じ語）
const PASSWORD_REQUIRED: &str = "password_required";

/// unrar がパスワードで失敗したか。終了コード 11 は「パスワードが違う」（unrar の説明書き）。
/// 名前まで隠した書庫で -p- を付けたときの出方は試していないので、メッセージの言い回しも見る（推測）。
/// メッセージには書庫やファイルの名前も出るので、password という語だけでは見ない（名前に含まれることがある。T257）
fn is_password_error(code: Option<i32>, stderr: &str) -> bool {
    let e = stderr.to_ascii_lowercase();
    code == Some(11)
        || ["incorrect password", "password is incorrect", "wrong password", "enter password", "password required"]
            .iter()
            .any(|p| e.contains(p))
}

/// `unrar p` の失敗が、取り出したファイルの後ろ（書庫の残り）の壊れだけによるものか（T257）。
/// unrar は目的のファイルを出し終えたあとも書庫の見出しを読み進め、途中で切れた・壊れた書庫では
/// `Unexpected end of archive` / `Corrupt header is found` で失敗の終了コードを返す（本番の 3 件で、画像は最後まで出ていた）。
/// ファイルそのものの誤り（checksum error・CRC）があるときは、出た中身も壊れているので使わない
fn only_trailing_damage(stderr: &str) -> bool {
    let e = stderr.to_ascii_lowercase();
    let trailing = e.contains("unexpected end of archive") || e.contains("corrupt header");
    let entry_broken = e.contains("checksum error") || e.contains("crc failed") || e.contains("is corrupt");
    trailing && !entry_broken
}

fn handle_list_entries(params: &Value) -> Result<Value, String> {
    let path = params.get("path").and_then(|v| v.as_str()).ok_or("path が必要です")?;
    let unrar = unrar_path()?;

    // -scfr: パイプへの出力を UTF-8 にする。付けないと Windows の unrar はシステムのコードページ（日本語なら Shift_JIS）で
    // 出すので、UTF-8 として読むと日本語の名前が化け、その名前で `p` を頼んでも見つからず失敗していた（exit 10）
    // -c-: 書庫のコメントを出さない（コメントに「----」の行があると一覧の表の区切りと取り違えていた。T254）
    // -p-: パスワードを尋ねない（名前まで隠した書庫で入力を待たないように。T256）
    // -v: 分割された書庫は続きの巻まで一覧する（1 つ目の巻だけだと、その巻に入っている分しか出なかった。T243）
    let path = volume_path(path);
    let list = |all_volumes: bool| {
        let mut c = Command::new(&unrar);
        c.arg("l");
        if all_volumes {
            c.arg("-v");
        }
        c.arg("-scfr").arg("-c-").arg("-p-").arg(&path).output().map_err(|e| format!("unrar 起動失敗: {e}"))
    };
    let mut output = list(true)?;
    // 続きの巻が無い（欠けている）と -v は「Cannot find volume」で失敗するので、その巻だけで一覧し直す
    // （前は -v を付けずに、その巻に入っている分を出せていた）
    if !output.status.success() {
        output = list(false)?;
    }
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    if !output.status.success() && is_password_error(output.status.code(), &stderr) {
        return Err(PASSWORD_REQUIRED.to_string());
    }
    let (entries, encrypted) = parse_unrar_list_ex(&stdout);
    if !output.status.success() {
        // 途中で切れた・壊れた書庫は、unrar が読めた所までの一覧を出してから失敗する（本番で 89〜843 枚が出ていた。T256）。
        // 読めた所までを返す（表紙・ページはそこまで読める）。1 件も読めなければ今までどおり失敗
        if entries.is_empty() {
            return Err(format!("unrar l 失敗 (exit={:?}): {}", output.status.code(), stderr));
        }
        eprintln!("[archive-rar] 一覧が途中で止まったので、読めた {} 件を返す: {}", entries.len(), stderr.trim());
    }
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
    // パスワードの掛かったファイルのほかに読める画像・動画が無いなら、パスワード付きとして知らせる。
    // 本体は「画像なし」ではなく「パスワード付き」と出す（T256）
    if encrypted > 0 && out.is_empty() {
        return Err(PASSWORD_REQUIRED.to_string());
    }
    serde_json::to_value(out).map_err(|e| e.to_string())
}

fn handle_read_entry(params: &Value) -> Result<Value, String> {
    let path = params.get("path").and_then(|v| v.as_str()).ok_or("path が必要です")?;
    let entry_path = params.get("entryPath").and_then(|v| v.as_str()).ok_or("entryPath が必要です")?;
    let unrar = unrar_path()?;

    // p: 指定エントリの内容を標準出力へ。-ierr でバナーや進み具合などのメッセージを標準エラーに回す
    // （以前は -inul で全部出さなかった。失敗の理由を見るために、標準出力には中身だけ・標準エラーに理由。T257）
    // 分割された書庫の 2 つ目以降は 1 つ目の巻から読む（巻をまたぐファイルも続きの巻を順に読む。T243）
    let path = volume_path(path);
    let output = Command::new(&unrar)
        .arg("p")
        .arg("-ierr")
        .arg("-p-")
        .arg(&path)
        .arg(entry_path)
        .output()
        .map_err(|e| format!("unrar 起動失敗: {e}"))?;
    let stderr = String::from_utf8_lossy(&output.stderr);
    if !output.status.success() && is_password_error(output.status.code(), &stderr) {
        return Err(PASSWORD_REQUIRED.to_string());
    }
    if !output.status.success() && !output.stdout.is_empty() && only_trailing_damage(&stderr) {
        // 目的のファイルは出し終えていて、壊れているのは書庫の後ろだけ。出た中身を使う
        eprintln!("[archive-rar] 書庫の後ろが壊れているが、{entry_path} は取り出せた");
    } else if !output.status.success() {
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
    #[test]
    fn encrypted_rows_are_counted_and_not_listed() {
        // 名前を隠していない暗号化の書庫（本番の書庫と同じ形。名前は差し替え）
        let out = r"
Archive: C:\a.rar
Details: RAR 1.5

 Attributes       Size     Date    Time   Name
----------- ----------  ---------- -----  ----
*   ..A....     760981  2011-06-04 15:33  dir\001.jpg
*   ..A....     730875  2011-06-04 15:33  dir\002.jpg
    ...D...          0  2011-06-04 15:44  dir
----------- ----------  ---------- -----  ----
             1491856                    3
";
        let (list, encrypted) = parse_unrar_list_ex(out);
        assert!(list.is_empty());
        assert_eq!(encrypted, 2);
    }

    #[test]
    fn truncated_listing_keeps_the_entries_read_so_far() {
        // 途中で切れた書庫は、合計の行も閉じる区切り線も無いまま終わる
        let out = r"
 Attributes       Size     Date    Time   Name
----------- ----------  ---------- -----  ----
    ..A....    1073839  2009-06-10 00:02  dir\000a.jpg
    ..A....       2048  2009-06-10 00:02  dir\000b.jpg
";
        assert_eq!(parse_unrar_list(out).len(), 2);
    }

    #[test]
    fn password_errors_are_recognized() {
        assert!(is_password_error(Some(11), ""));
        assert!(is_password_error(Some(1), "Incorrect password for a.jpg"));
        assert!(!is_password_error(Some(1), "Unexpected end of archive"));
        // 名前に password を含むだけのファイルは、パスワード付きではない
        assert!(!is_password_error(Some(1), "------ Printing password_list.jpg\nUnexpected end of archive"));
    }

    #[test]
    fn trailing_damage_is_told_apart_from_a_broken_entry() {
        // 本番の途中で切れた書庫の出方（-ierr）
        assert!(only_trailing_damage("Extracting from a.rar\n------ Printing dir\\0001.jpg\n  3%\nUnexpected end of archive\nTotal error : 1"));
        assert!(only_trailing_damage("Corrupt header is found\nTotal error : 1"));
        // ファイルそのものが壊れているときは使わない
        assert!(!only_trailing_damage("dir\\0001.jpg : checksum error\nUnexpected end of archive"));
        // ほかの失敗（開けない等）も使わない
        assert!(!only_trailing_damage("Cannot open a.rar"));
    }

    #[test]
    fn archive_comment_with_dashes_is_not_a_table() {
        // 書庫のコメントに区切り線がある一覧（実ライブラリの書庫で実際にある形。名前は差し替え）
        let out = r"
UNRAR 7.23 x64 freeware

Archive comment:
Site.example

----------------------------------
 
----------------------------------

Archive: C:\a.rar
Details: RAR 1.5

 Attributes       Size     Date    Time   Name
----------- ----------  ---------- -----  ----
    ..A....    1073839  2009-06-10 00:02  dir\000a.jpg
    ..A....       2048  2009-06-10 00:02  dir\000b.jpg
----------- ----------  ---------- -----  ----
             1075887                    3
";
        let list = parse_unrar_list(out);
        assert_eq!(list, vec![(r"dir\000a.jpg".to_string(), 1073839), (r"dir\000b.jpg".to_string(), 2048)]);
    }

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
    fn reads_every_volume_table_and_merges_split_files() {
        // `unrar l -v` の出力: 巻ごとに表が並び、巻をまたぐファイル（b.jpg）は両方に出る
        let output = concat!(
            "Archive: x.part1.rar\n",
            " Attributes       Size     Date    Time   Name\n",
            "----------- ----------  ---------- -----  ----\n",
            "    ..A....       100  2010-09-09 21:21  book/a.jpg\n",
            "    ..A....       150  2010-09-09 21:21  book/b.jpg\n",
            "----------- ----------  ---------- -----  ----\n",
            "                  250  volume 1          2\n",
            "\n",
            "Archive: x.part2.rar\n",
            " Attributes       Size     Date    Time   Name\n",
            "----------- ----------  ---------- -----  ----\n",
            "    ..A....       200  2010-09-09 21:21  book/b.jpg\n",
            "    ..A....       300  2010-09-09 21:21  book/c.jpg\n",
            "----------- ----------  ---------- -----  ----\n",
            "                  500  volume 2          2\n",
        );
        assert_eq!(
            parse_unrar_list(output),
            vec![
                ("book/a.jpg".to_string(), 100),
                ("book/b.jpg".to_string(), 200),
                ("book/c.jpg".to_string(), 300),
            ]
        );
    }

    #[test]
    fn finds_first_volume_name() {
        assert_eq!(first_volume_name(r"D:\a\Book.part2.rar").as_deref(), Some(r"D:\a\Book.part1.rar"));
        assert_eq!(first_volume_name(r"D:\a\Book.part03.rar").as_deref(), Some(r"D:\a\Book.part01.rar"));
        assert_eq!(first_volume_name(r"D:\a\Book.PART2.RAR").as_deref(), Some(r"D:\a\Book.PART1.RAR"));
        assert_eq!(first_volume_name(r"D:\a\Book.part1.rar"), None);
        assert_eq!(first_volume_name(r"D:\a\Book.rar"), None);
        assert_eq!(first_volume_name(r"D:\a\Book.partX.rar"), None);
        assert_eq!(first_volume_name(r"D:\a\Book.part2.zip"), None);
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
