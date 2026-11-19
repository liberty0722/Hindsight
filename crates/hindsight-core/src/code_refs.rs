//! 会话里引用过的源码路径(`SessionCodeRef`)。与 `SessionFileRef`(指向转录文件本体)严格区分:
//! 那是"这份会话存在哪个文件里",这是"这份会话谈到过哪些源码"。只在打开详情时按需解析,
//! 不入库、不进 FTS5 索引,全程只读。
//!
//! 路径归属一律来自会话自带的 `project_root` 与工具调用里的结构化字段,绝不在本机按同名
//! 文件推断:相对路径只以会话声明的、本机绝对且存在的项目目录为基准解。远程会话(`host`
//! 非空)不做任何磁盘探测,也不做存在性过滤——那台机器的文件系统本机看不到。

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::models::TranscriptMessage;

/// 一次引用是从哪儿认出来的
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum CodeRefSource {
    /// 会话正文里保守识别出的 `path` / `path:line`
    Prose,
    /// 工具 Input 里的结构化路径(Read / read_file / view_file 一类)
    ToolInput,
    /// 工具 Output 里的结构化路径
    ToolOutput,
    /// 工具改动(diff)里的 `edits[].path`
    Diff,
}

/// 会话内引用过的一处源码位置
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionCodeRef {
    /// 转录里出现的原样路径(展示 / tooltip 用;归属解析由 UI 的 resolve_link 统一负责)
    pub path: String,
    /// 归一化后的分组 key(`changes::path_key`),用于去重
    pub key: String,
    /// `path:line` 里认出的行号(结构化来源没有行号)
    pub line: Option<usize>,
    pub source: CodeRefSource,
    /// 与 FTS 一致的会话内序号(搜索跳转锚点)
    pub seq: i64,
    /// 引用所在消息在 `messages` 里的下标
    pub msg_ix: usize,
}

/// 工具参数/输出里认路径用的键,与 `diff.rs` 的 PATH_KEYS 同口径
const PATH_KEYS: &[&str] = &[
    "file_path",
    "filePath",
    "path",
    "target_file",
    "targetFile",
    "file",
    "filename",
];

struct Candidate {
    raw: String,
    line: Option<usize>,
    source: CodeRefSource,
    seq: i64,
    msg_ix: usize,
}

fn add(
    cands: &mut Vec<Candidate>,
    raw: String,
    line: Option<usize>,
    source: CodeRefSource,
    seq: i64,
    msg_ix: usize,
) {
    if !raw.trim().is_empty() {
        cands.push(Candidate {
            raw,
            line,
            source,
            seq,
            msg_ix,
        });
    }
}

/// 从一条会话里按需提取引用过的源码路径:
/// - 结构化数据优先(工具 `edits[].path`、Read 类工具参数、结构化输出),**不从
///   `input_preview` 自由文本硬猜**;
/// - 正文只做保守的 `path:line` / 绝对路径识别,不把代码块里的普通文字、URL、纯数字
///   误判成路径;
/// - 本地会话只读地校验解析后的路径是否存在,远程会话完全不探测磁盘;
/// - 按 `key` 去重并保留首次出现的 `seq`/`msg_ix`,结果按 `seq` 排序。
pub fn collect(
    messages: &[TranscriptMessage],
    project_root: &str,
    host: &str,
) -> Vec<SessionCodeRef> {
    let remote = !host.trim().is_empty();
    // 唯一碰磁盘的判断:本地会话要求 project_root 是绝对且存在的目录,否则相对路径无法
    // 安全落地。`remote` 时短路,连 is_dir() 都不调用。
    let root_ok = !remote && !project_root.is_empty() && {
        let p = Path::new(project_root);
        p.is_absolute() && p.is_dir()
    };

    let mut cands: Vec<Candidate> = Vec::new();

    // Diff:复用 changes::collect 的按 key 归组(它读的就是 edits[].path),每个文件取
    // 首次改动所在的 seq/msg_ix。
    for f in crate::changes::collect(messages, project_root) {
        if let Some(first) = f.edits.first() {
            add(
                &mut cands,
                f.path.clone(),
                None,
                CodeRefSource::Diff,
                first.seq,
                first.msg_ix,
            );
        }
    }

    for (msg_ix, m) in messages.iter().enumerate() {
        for call in &m.tool_calls {
            // ToolInput:Read 类工具的结构化参数(collect_read_turns 用的同一把 read_path)
            if let Some(raw) = call.input.as_deref() {
                if let Ok(v) = serde_json::from_str::<Value>(raw) {
                    if let Some(p) = crate::diff::read_path(&call.name, &v) {
                        add(&mut cands, p, None, CodeRefSource::ToolInput, m.seq, msg_ix);
                    }
                }
            }
            // ToolOutput:结构化输出里的路径键(仍是结构化字段,不是自由文本硬猜)
            if let Some(raw) = call.output.as_deref() {
                if let Ok(v) = serde_json::from_str::<Value>(raw) {
                    let mut paths = Vec::new();
                    structured_output_paths(&v, &mut paths, 0);
                    for p in paths {
                        add(
                            &mut cands,
                            p,
                            None,
                            CodeRefSource::ToolOutput,
                            m.seq,
                            msg_ix,
                        );
                    }
                }
            }
        }
        // Prose:正文保守识别
        for (p, line) in prose_paths(&m.text) {
            add(&mut cands, p, line, CodeRefSource::Prose, m.seq, msg_ix);
        }
    }

    // 稳定排序:同一 key 的多处引用只留 (seq, msg_ix) 最小的那条 = 首次出现;
    // 结果本身即按 seq 排好。
    cands.sort_by_key(|c| (c.seq, c.msg_ix));
    let mut seen: HashSet<String> = HashSet::new();
    let mut out = Vec::new();
    for c in cands {
        let raw = c.raw.trim();
        let key = crate::changes::path_key(raw, project_root);
        if !seen.insert(key.clone()) {
            continue;
        }
        // 本地会话做只读存在性校验:相对路径只挂到确认过的项目根下,解不出来或文件
        // 不在就丢弃,绝不退而求其次去本机找同名文件。远程会话跳过这一步。
        if !remote {
            let Some(abs) = local_abs(raw, project_root, root_ok) else {
                continue;
            };
            if !abs.exists() {
                continue;
            }
        }
        out.push(SessionCodeRef {
            path: raw.to_string(),
            key,
            line: c.line,
            source: c.source,
            seq: c.seq,
            msg_ix: c.msg_ix,
        });
    }
    out
}

/// 把候选路径解成本机可校验的绝对路径。None = 项目根失效、相对路径无法安全落地。
fn local_abs(raw: &str, project_root: &str, root_ok: bool) -> Option<PathBuf> {
    let raw = raw.trim();
    if looks_absolute(raw) {
        Some(PathBuf::from(raw))
    } else if root_ok {
        Some(Path::new(project_root).join(raw))
    } else {
        None
    }
}

/// 与 changes::path_key 的绝对判据一致:`/`、`~/`、Windows 盘符
fn looks_absolute(p: &str) -> bool {
    let n = p.replace('\\', "/");
    n.starts_with('/')
        || n.starts_with("~/")
        || (n.as_bytes().len() >= 2
            && n.as_bytes()[0].is_ascii_alphabetic()
            && n.as_bytes()[1] == b':')
}

/// 结构化输出里认路径:只看已知路径键的字符串值,再用正文同一把保守判据过一遍,
/// 递归深度有限,避免把一大段工具结果里的普通词当路径
fn structured_output_paths(v: &Value, out: &mut Vec<String>, depth: usize) {
    if depth > 2 {
        return;
    }
    match v {
        Value::Object(map) => {
            for (k, val) in map {
                if PATH_KEYS.contains(&k.as_str()) {
                    if let Some(s) = val.as_str() {
                        if let Some((p, _)) = parse_path_token(s.trim()) {
                            out.push(p);
                        }
                    }
                } else if matches!(val, Value::Object(_) | Value::Array(_)) {
                    structured_output_paths(val, out, depth + 1);
                }
            }
        }
        Value::Array(items) => {
            for item in items {
                structured_output_paths(item, out, depth + 1);
            }
        }
        _ => {}
    }
}

/// 正文里保守找路径:按空白切词、剥掉包裹标点后逐词判定
fn prose_paths(text: &str) -> Vec<(String, Option<usize>)> {
    let mut out = Vec::new();
    for word in text.split_whitespace() {
        let token = trim_token(word);
        if let Some((p, line)) = parse_path_token(token) {
            out.push((p, line));
        }
    }
    out
}

/// 剥掉包裹用的引号/反引号/括号/句读;前导 `.` 保留(`./相对路径`)
fn trim_token(s: &str) -> &str {
    let s = s.trim_start_matches(|c: char| "`\"'(<[{,;".contains(c));
    s.trim_end_matches(|c: char| "`\"')>]},;.!?:".contains(c))
}

/// 把一个词判成 `路径[:行号]`。保守:必须带目录分隔符、末段带文件扩展名、含字母,
/// 且不带 URL 的 `://`、括号、markdown 链接残留。纯数字、代码块里的普通文字、
/// `self.foo` 这类都不认。
fn parse_path_token(token: &str) -> Option<(String, Option<usize>)> {
    if token.is_empty() || token.contains("://") {
        return None;
    }
    // 尾部的 `:数字` 当行号;盘符里的 `C:` 因为数字判据不成立会整体保留
    let (path, line) = match token.rsplit_once(':') {
        Some((p, n))
            if !p.is_empty()
                && !n.is_empty()
                && n.len() <= 7
                && n.chars().all(|c| c.is_ascii_digit()) =>
        {
            (p, n.parse::<usize>().ok())
        }
        _ => (token, None),
    };
    if path.contains(|c: char| "()[]<>\"'".contains(c)) {
        return None;
    }
    // 必须带目录分隔符:不带目录的裸词、self.foo、纯数字一律不算路径
    if !path.contains('/') && !path.contains('\\') {
        return None;
    }
    // 末段必须有文件扩展名
    let last = path.rsplit(|c| c == '/' || c == '\\').next().unwrap_or("");
    let dot = last.rfind('.')?;
    let ext = &last[dot + 1..];
    if ext.is_empty()
        || ext.len() > 8
        || !ext.chars().all(|c| c.is_ascii_alphanumeric())
        || !path.chars().any(|c| c.is_ascii_alphabetic())
    {
        return None;
    }
    Some((path.to_string(), line))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::{EditHunk, EditKind, FileEdit, MessageKind, Role, ToolCallView};

    fn edit(path: &str) -> FileEdit {
        FileEdit {
            path: path.into(),
            kind: EditKind::Update,
            hunks: vec![EditHunk {
                old: "a".into(),
                new: "b".into(),
            }],
            truncated: false,
            added: 1,
            removed: 1,
            after: None,
            before: None,
        }
    }

    fn call(
        name: &str,
        input: Option<&str>,
        output: Option<&str>,
        preview: &str,
        edits: Vec<FileEdit>,
    ) -> ToolCallView {
        ToolCallView {
            id: String::new(),
            name: name.into(),
            input_preview: preview.into(),
            input: input.map(str::to_string),
            output: output.map(str::to_string),
            is_error: false,
            child_id: None,
            edits,
        }
    }

    fn msg(seq: i64, text: &str, tool_calls: Vec<ToolCallView>) -> TranscriptMessage {
        TranscriptMessage {
            seq,
            role: Role::Assistant,
            kind: MessageKind::Text,
            text: text.into(),
            truncated: false,
            tool_calls,
            thinking: None,
            timestamp: None,
            model: None,
            images: Vec::new(),
        }
    }

    /// 在本地临时项目里造出这些相对路径对应的真实文件
    fn touch(root: &Path, rel: &[&str]) {
        for r in rel {
            let p = root.join(r);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(&p, "x\n").unwrap();
        }
    }

    fn sources(refs: &[SessionCodeRef]) -> Vec<CodeRefSource> {
        refs.iter().map(|r| r.source).collect()
    }

    #[test]
    fn diff_read_and_structured_output_paths() {
        let dir = tempfile::tempdir().unwrap();
        touch(dir.path(), &["src/a.rs", "src/lib.rs", "src/out.rs"]);
        let root = dir.path().to_str().unwrap();
        let messages = vec![
            msg(
                1,
                "",
                vec![call("Edit", None, None, "", vec![edit("src/a.rs")])],
            ),
            msg(
                2,
                "",
                vec![call(
                    "read_file",
                    Some(r#"{"file_path":"src/lib.rs"}"#),
                    None,
                    "",
                    vec![],
                )],
            ),
            msg(
                3,
                "",
                vec![call(
                    "exec",
                    None,
                    Some(r#"{"path":"src/out.rs","matches":1}"#),
                    "",
                    vec![],
                )],
            ),
        ];
        let refs = collect(&messages, root, "");
        assert_eq!(refs.len(), 3, "每个文件只留一条: {:?}", refs);
        let mut s = sources(&refs);
        s.sort_by_key(|x| *x as u8);
        assert!(s.contains(&CodeRefSource::Diff));
        assert!(s.contains(&CodeRefSource::ToolInput));
        assert!(s.contains(&CodeRefSource::ToolOutput));
        let a = refs
            .iter()
            .find(|r| r.source == CodeRefSource::Diff)
            .unwrap();
        assert_eq!(a.path, "src/a.rs");
        assert_eq!((a.seq, a.msg_ix), (1, 0));
        assert_eq!(a.key, crate::changes::path_key("src/a.rs", root));
        let lib = refs
            .iter()
            .find(|r| r.source == CodeRefSource::ToolInput)
            .unwrap();
        assert_eq!(lib.path, "src/lib.rs");
        assert_eq!((lib.seq, lib.msg_ix), (2, 1));
        // 结果按 seq 排序
        assert!(refs.windows(2).all(|w| w[0].seq <= w[1].seq));
    }

    #[test]
    fn prose_path_line_is_conservative_and_ignores_preview() {
        let dir = tempfile::tempdir().unwrap();
        touch(dir.path(), &["src/auth.rs", "src/ghost.rs"]);
        let root = dir.path().to_str().unwrap();
        // 真正的 path:line 在正文里;URL、纯数字、代码块普通文字、self.foo 都不该被认成路径
        let text = "请检查 `src/auth.rs:88` 的实现 https://example.com/src/no.rs 42 \
                     let x = 1; self.foo 见 (src/auth.rs:88).";
        // input_preview 里塞一个本机确实存在的路径,但结构化数据里没有——绝不能从它硬猜
        let messages = vec![msg(
            7,
            text,
            vec![call("grep", None, None, "src/ghost.rs:3", vec![])],
        )];
        let refs = collect(&messages, root, "");
        assert_eq!(refs.len(), 1, "只认正文那条: {:?}", refs);
        let r = &refs[0];
        assert_eq!(r.source, CodeRefSource::Prose);
        assert_eq!(r.path, "src/auth.rs");
        assert_eq!(r.line, Some(88));
        assert_eq!((r.seq, r.msg_ix), (7, 0));
        // ghost.rs 只出现在 input_preview,不得被收集
        assert!(refs.iter().all(|x| !x.path.contains("ghost")));
        // 各种不该误判的词
        for junk in [
            "https://example.com/src/no.rs",
            "42",
            "let",
            "self.foo",
            "123:456",
            "[foo](src/a.rs)",
        ] {
            assert!(
                parse_path_token(junk.trim()).is_none(),
                "误判为路径: {junk}"
            );
        }
    }

    #[test]
    fn remote_session_does_no_disk_probing() {
        // 项目根指向本机一个根本不存在的目录,文件也不存在;本地会话会因存在性校验
        // 全部丢弃,远程会话一律不做磁盘探测、原样保留引用(远程只读)。
        let messages = vec![msg(
            5,
            "",
            vec![call("Edit", None, None, "", vec![edit("src/remote.rs")])],
        )];
        let bogus = "/definitely/not/a/local/project";
        assert_eq!(
            collect(&messages, bogus, "").len(),
            0,
            "本地:解不出/不存在则丢"
        );
        let remote = collect(&messages, bogus, "ssh-host");
        assert_eq!(remote.len(), 1, "远程:不做任何磁盘探测,保留引用");
        assert_eq!(remote[0].path, "src/remote.rs");
        assert_eq!(remote[0].source, CodeRefSource::Diff);

        // 项目根真实存在但目标文件不在:本地仍过滤,远程不受影响
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().to_str().unwrap();
        assert_eq!(collect(&messages, root, "").len(), 0);
        assert_eq!(collect(&messages, root, "ssh-host").len(), 1);

        // 文件造出来后本地才认
        touch(dir.path(), &["src/remote.rs"]);
        assert_eq!(collect(&messages, root, "").len(), 1);
    }

    #[test]
    fn dedup_keeps_first_occurrence_and_sorts_by_seq() {
        let dir = tempfile::tempdir().unwrap();
        touch(dir.path(), &["src/shared.rs"]);
        let root = dir.path().to_str().unwrap();
        // 同一文件先在正文被提到(seq 1),再被 diff 改动(seq 4)、被 Read 读(seq 9)
        let messages = vec![
            msg(1, "先看 src/shared.rs:7", vec![]),
            msg(
                4,
                "",
                vec![call("Edit", None, None, "", vec![edit("src/shared.rs")])],
            ),
            msg(
                9,
                "",
                vec![call(
                    "read_file",
                    Some(r#"{"path":"src/shared.rs"}"#),
                    None,
                    "",
                    vec![],
                )],
            ),
        ];
        let refs = collect(&messages, root, "");
        assert_eq!(refs.len(), 1, "按 key 去重: {:?}", refs);
        let r = &refs[0];
        assert_eq!(r.source, CodeRefSource::Prose, "保留首次出现的来源");
        assert_eq!((r.seq, r.msg_ix), (1, 0));
        assert_eq!(r.line, Some(7));
    }

    #[test]
    fn parse_path_token_recognizes_absolute_paths_and_line_numbers() {
        for (token, path, line) in [
            (
                "/etc/hindsight/config.toml",
                "/etc/hindsight/config.toml",
                None,
            ),
            ("~/work/src/main.rs", "~/work/src/main.rs", None),
            (r"C:\proj\src\a.rs:42", r"C:\proj\src\a.rs", Some(42)),
            ("D:/proj/src/a.rs", "D:/proj/src/a.rs", None),
            ("./src/app.tsx:3", "./src/app.tsx", Some(3)),
        ] {
            assert_eq!(
                parse_path_token(token),
                Some((path.to_string(), line)),
                "{token}"
            );
            assert!(looks_absolute(path) || path.starts_with("./"));
        }
        // 不带分隔符 / 无扩展名 / 纯数字都不是路径
        for junk in ["a.rs", "self.foo", "42", "src/noext", "http://x.com/a.rs"] {
            assert!(parse_path_token(junk).is_none(), "误判: {junk}");
        }
    }
}
