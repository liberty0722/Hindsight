//! 会话正文的文件链接。路径归属来自会话,不能从本机同名文件推断。
use std::borrow::Cow;
use std::collections::HashSet;
use std::path::{Path, PathBuf};

use gpui::{App, ClickEvent, MouseButton, SharedString, Window};
use gpui_component::{notification::Notification, text::TextView, WindowExt as _};
use percent_encoding::percent_decode_str;
use url::Url;

use crate::i18n::t;

/// 正文链接与路径 chip 共用的落点判定。归属规则只在这里/`resolve_link` 一处,
/// 免得 linkify 出来的链接和手写 Markdown 链接被解析成两套语义。
pub(crate) fn open_session_href(
    href: &str,
    remote: bool,
    project_path: &str,
    window: &mut Window,
    cx: &mut App,
) {
    match resolve_link(href, remote, project_path, dirs::home_dir) {
        LinkTarget::External => cx.open_url(href),
        LinkTarget::File(path) => {
            if let Some(path) = path.to_str() {
                hindsight_core::services::terminal::open_in_file_manager(path);
            } else {
                window.push_notification(
                    Notification::info(t("The linked path is unavailable on this machine.")),
                    cx,
                );
            }
        }
        LinkTarget::Remote => window.push_notification(
            Notification::info(t(
                "Remote sessions are read-only — files stay on the remote host",
            )),
            cx,
        ),
        LinkTarget::Unavailable => window.push_notification(
            Notification::info(t("The linked path is unavailable on this machine.")),
            cx,
        ),
        LinkTarget::Ignore => {}
    }
}

/// 聊天页「应用内打开文件」用:把 href 解析成本机确实存在的**文件**路径字符串。
/// 与 `resolve_local_path` 同一套归属规则,只是返回字符串(给抽屉的 selected);
/// 外链 / 远程 / 目录 / 不存在的路径返回 None,调用方据此回退到 `open_session_href`
/// 的系统文件管理器行为,不丢原有能力。
pub(crate) fn chat_file_path(href: &str, remote: bool, project_path: &str) -> Option<String> {
    match resolve_link(href, remote, project_path, dirs::home_dir) {
        LinkTarget::File(path) if path.is_file() => path.to_str().map(|s| s.to_string()),
        _ => None,
    }
}

pub(crate) fn with_session_links(view: TextView, host: &str, project_path: &str) -> TextView {
    let remote = !host.is_empty();
    let project_path = project_path.to_owned();
    view.on_link_click(move |href, event, window, cx| {
        // 组件设置 handler 后会连右键一起转发,须保留默认激活规则。
        let activate = match event {
            ClickEvent::Mouse(click) => {
                matches!(click.up.button, MouseButton::Left | MouseButton::Middle)
            }
            ClickEvent::Keyboard(_) => true,
            ClickEvent::Touch(click) => !click.long_press,
        };
        if !activate {
            return;
        }
        open_session_href(href, remote, &project_path, window, cx);
    })
}

// ============================================================================
// 裸路径 linkify：TextView 只有「Markdown Link → TextMark.link」一条行内可点通路，
// 没有自定义行内节点/chip（inline Markdown plugin 会直接 panic）。所以在渲染前把
// `DESIGN.md:198` 这类裸路径改写成 `[DESIGN.md:198](<DESIGN.md:198>)`，点击时仍由
// `resolve_link` 判归属——归属规则只有一份，不另起一套。
// ============================================================================

#[derive(Debug, Clone, PartialEq, Eq)]
struct PathToken {
    start: usize,
    end: usize,
    href: String,
    line: Option<usize>,
}

/// 只认文本型源码/配置扩展名，且扩展名首字符必须是字母、长度 ≤8。
/// 图片、二进制、版本号（v0.5.2 / 1.2.3）都不进这张表。
const PATH_EXTS: &[&str] = &[
    "rs",
    "py",
    "pyi",
    "js",
    "jsx",
    "mjs",
    "cjs",
    "ts",
    "tsx",
    "mts",
    "cts",
    "go",
    "java",
    "c",
    "h",
    "cc",
    "cpp",
    "cxx",
    "hpp",
    "hh",
    "cs",
    "rb",
    "php",
    "swift",
    "kt",
    "kts",
    "scala",
    "sh",
    "bash",
    "zsh",
    "fish",
    "ps1",
    "bat",
    "cmd",
    "sql",
    "html",
    "htm",
    "css",
    "scss",
    "less",
    "sass",
    "vue",
    "svelte",
    "json",
    "jsonc",
    "yaml",
    "yml",
    "toml",
    "xml",
    "md",
    "mdx",
    "markdown",
    "txt",
    "rst",
    "proto",
    "graphql",
    "gql",
    "dart",
    "lua",
    "r",
    "ex",
    "exs",
    "erl",
    "hrl",
    "hs",
    "ml",
    "mli",
    "fs",
    "fsx",
    "clj",
    "cljs",
    "vim",
    "ini",
    "cfg",
    "conf",
    "env",
    "lock",
    "gradle",
    "mk",
    "make",
    "gitignore",
    "gitattributes",
    "editorconfig",
    "csv",
    "tsv",
];

/// 只收 ASCII 路径字符：CJK 字母若算进 token，`见DESIGN.md:198` 会连成
/// `见DESIGN.md:198` 被误判成文件名。中文路径留给后续迭代单独放宽。
fn is_path_char(c: char) -> bool {
    c.is_ascii_alphanumeric()
        || matches!(
            c,
            '_' | '-' | '.' | '/' | '\\' | ':' | '+' | '@' | '#' | '%' | '~'
        )
}

/// 把一个候选 token 解析成 (实际占用长度, href, 行号)。返回 None 表示不是路径。
/// 裸文件名（不含 `/`）必须带 `:行号`，否则 `Node.js`、`Cargo.toml` 这类普通词会被误判。
fn parse_path_token(raw: &str) -> Option<(usize, String, Option<usize>)> {
    let mut used = raw.len();
    while used > 0 {
        let c = raw[..used].chars().next_back()?;
        if matches!(c, '.' | ',' | ':' | ';' | '-') {
            used -= c.len_utf8();
        } else {
            break;
        }
    }
    let s = &raw[..used];
    if s.is_empty() || s.contains("://") || s.starts_with("www.") {
        return None;
    }
    let (path_part, line) = match s.rsplit_once(':') {
        Some((p, n))
            if !p.is_empty()
                && n.len() <= 8
                && n.bytes().all(|b| b.is_ascii_digit())
                && n.parse::<usize>().ok().is_some_and(|v| v > 0) =>
        {
            (p, n.parse::<usize>().ok())
        }
        _ => (s, None),
    };
    let has_separator = path_part.contains('/') || path_part.contains('\\');
    if !has_separator && line.is_none() {
        return None;
    }
    // `foo@bar.rs` 更像邮箱；`@scope/pkg` 这类包名也不当文件。
    if !has_separator && path_part.contains('@') {
        return None;
    }
    let basename = path_part
        .rsplit(|c| c == '/' || c == '\\')
        .next()
        .unwrap_or(path_part);
    let (stem, ext) = basename.rsplit_once('.')?;
    if ext.is_empty()
        || ext.len() > 8
        || !ext.starts_with(|c: char| c.is_ascii_alphabetic())
        || !ext.bytes().all(|b| b.is_ascii_alphanumeric())
        || stem.is_empty()
        || !stem.chars().any(|c| c.is_ascii_alphabetic())
        || !PATH_EXTS.contains(&ext.to_ascii_lowercase().as_str())
    {
        return None;
    }
    // 盘符路径统一成 `/`：Markdown 的 `<...>` destination 会把 `\.` 当转义吞掉
    // 反斜杠，而 `C:/...` 仍能被 `windows_path` 认出。UNC 不能这样归一化，
    // `//server/...` 会被 `local_path` 拒绝；保留反斜杠语义并百分号编码，
    // 点击时 `existing_local_path` 解码回 `\\server\share\...`。
    let mut href = if path_part.starts_with("\\\\") {
        path_part.replace('\\', "%5C")
    } else {
        path_part.replace('\\', "/")
    };
    if let Some(l) = line {
        href.push(':');
        href.push_str(&l.to_string());
    }
    Some((used, href, line))
}

/// 标出一行里「可以改写」的字节。代码块、行内代码、已有链接/图片、autolink、
/// HTML 标签、Markdown 转义、引用定义一律排除——改写它们会污染复制出来的代码
/// 或生成嵌套链接。
fn protect_line(line: &str, mask: &mut [bool]) {
    for (i, c) in line.char_indices() {
        let ok = is_path_char(c);
        for b in i..i + c.len_utf8() {
            mask[b] = ok;
        }
    }
    let trimmed = line.trim_start();
    if trimmed.starts_with('[') && trimmed.contains("]: ") {
        mask.fill(false);
        return;
    }
    let bytes = line.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'`' => {
                let start = i;
                while i < bytes.len() && bytes[i] == b'`' {
                    i += 1;
                }
                let fence = i - start;
                let mut closed = None;
                let mut j = i;
                while j < bytes.len() {
                    if bytes[j] == b'`' {
                        let s = j;
                        while j < bytes.len() && bytes[j] == b'`' {
                            j += 1;
                        }
                        if j - s == fence {
                            closed = Some(j);
                            break;
                        }
                    } else {
                        j += 1;
                    }
                }
                let end = closed.unwrap_or(bytes.len());
                for b in start..end {
                    mask[b] = false;
                }
                i = end;
            }
            b'[' => {
                let start = i;
                let mut depth = 1usize;
                i += 1;
                while i < bytes.len() && depth > 0 {
                    match bytes[i] {
                        b'[' => depth += 1,
                        b']' => depth -= 1,
                        _ => {}
                    }
                    i += 1;
                }
                // `](...)`：destination 也不能被改写
                if i < bytes.len() && bytes[i] == b'(' {
                    let mut d = 1usize;
                    i += 1;
                    while i < bytes.len() && d > 0 {
                        match bytes[i] {
                            b'(' => d += 1,
                            b')' => d -= 1,
                            _ => {}
                        }
                        i += 1;
                    }
                }
                for b in start..i.min(bytes.len()) {
                    mask[b] = false;
                }
            }
            b'<' => {
                let start = i;
                i += 1;
                while i < bytes.len() && bytes[i] != b'>' {
                    i += 1;
                }
                if i < bytes.len() {
                    i += 1;
                }
                for b in start..i.min(bytes.len()) {
                    mask[b] = false;
                }
            }
            // 只有 `\` 不在路径内部时才是 Markdown 转义；否则 `C:\.cargo\a.rs`
            // 会从 `\.` 处被切断。UNC 开头的 `\\` 也不当转义。
            b'\\'
                if i + 1 < bytes.len()
                    && bytes[i + 1].is_ascii_punctuation()
                    && bytes[i + 1] != b'\\'
                    && (i == 0 || !is_path_char(bytes[i - 1] as char)) =>
            {
                mask[i] = false;
                mask[i + 1] = false;
                i += 2;
            }
            _ => i += 1,
        }
    }
}

fn find_path_tokens(text: &str) -> Vec<PathToken> {
    let mut out = Vec::new();
    let mut base = 0usize;
    let mut fence: Option<(u8, usize)> = None;
    for raw_line in text.split_inclusive('\n') {
        let line = raw_line.trim_end_matches('\n').trim_end_matches('\r');
        let trimmed = line.trim_start();
        let indent = line.len() - trimmed.len();
        let fence_run = if trimmed.starts_with('`') || trimmed.starts_with('~') {
            let c = trimmed.as_bytes()[0];
            let n = trimmed.bytes().take_while(|&b| b == c).count();
            (n >= 3).then_some((c, n))
        } else {
            None
        };
        if let Some((fc, fl)) = fence {
            if fence_run.is_some_and(|(c, n)| c == fc && n >= fl) {
                fence = None;
            }
        } else if let Some(run) = fence_run {
            fence = Some(run);
        } else if indent < 4 {
            let mut mask = vec![false; line.len()];
            protect_line(line, &mut mask);
            let mut i = 0;
            while i < line.len() {
                if !mask[i] {
                    i += 1;
                    continue;
                }
                let start = i;
                while i < line.len() && mask[i] {
                    i += 1;
                }
                if let Some((used, href, ln)) = parse_path_token(&line[start..i]) {
                    out.push(PathToken {
                        start: base + start,
                        end: base + start + used,
                        href,
                        line: ln,
                    });
                }
            }
        }
        base += raw_line.len();
    }
    out
}

/// 渲染前的预处理。没有命中时零分配（Cow::Borrowed），命中时只改写裸路径，
/// 其余字节原样保留。远程/无项目归属时不在这里做磁盘探测：点击时由
/// `resolve_link` 决定 File / Remote / Unavailable，和手写链接完全一致。
pub(crate) fn linkify_session_paths(text: &str) -> Cow<'_, str> {
    let tokens = find_path_tokens(text);
    if tokens.is_empty() {
        return Cow::Borrowed(text);
    }
    let mut out = String::with_capacity(text.len() + tokens.len() * 24);
    let mut last = 0;
    for tok in tokens {
        if tok.start < last {
            continue;
        }
        out.push_str(&text[last..tok.start]);
        out.push('[');
        for c in text[tok.start..tok.end].chars() {
            if matches!(c, '\\' | '[' | ']' | '*' | '_' | '`') {
                out.push('\\');
            }
            out.push(c);
        }
        out.push_str("](<");
        out.push_str(&tok.href);
        out.push_str(">)");
        last = tok.end;
    }
    out.push_str(&text[last..]);
    Cow::Owned(out)
}

/// `TextView::markdown` 收 `SharedString`：没有命中时复用原来的 Arc，不额外分配。
pub(crate) fn linkify_shared(text: SharedString) -> SharedString {
    match linkify_session_paths(&text) {
        Cow::Borrowed(_) => text,
        Cow::Owned(s) => s.into(),
    }
}

/// 工具过程卡片里展示的去重路径 chip（label, href）。正文仍是纯文本，chip 点击
/// 走和正文链接同一个 `open_session_href`。
pub(crate) fn session_path_chips(text: &str, limit: usize) -> Vec<(String, String)> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for tok in find_path_tokens(text) {
        if out.len() >= limit {
            break;
        }
        if !seen.insert(tok.href.clone()) {
            continue;
        }
        out.push((text[tok.start..tok.end].to_string(), tok.href));
    }
    out
}

#[derive(Debug, PartialEq, Eq)]
enum LinkTarget {
    External,
    File(PathBuf),
    Remote,
    Unavailable,
    Ignore,
}

/// 项目上下文抽屉(Files / Preview)与正文链接共用同一套归属解析规则:
/// 只认本机确实存在的文件,绝不按同名文件推断;目录交给 `open_in_file_manager`。
pub(crate) fn resolve_local_path(href: &str, project_path: &str) -> Option<PathBuf> {
    match resolve_link(href, false, project_path, dirs::home_dir) {
        LinkTarget::File(path) if path.is_file() => Some(path),
        _ => None,
    }
}

fn resolve_link(
    href: &str,
    remote: bool,
    project_path: &str,
    home_dir: impl FnOnce() -> Option<PathBuf>,
) -> LinkTarget {
    if href.is_empty() || href.starts_with('#') {
        return LinkTarget::Ignore;
    }
    // 盘符须先于 scheme 识别,否则 C:/... 会被交给 URL 打开器。
    let windows = windows_path(href);
    let scheme = (!windows)
        .then(|| url_scheme(href))
        .flatten()
        .filter(|scheme| {
            // A bare filename such as main.rs:11 also matches URL scheme syntax.
            // Prefer file semantics for dotted names followed only by a line number,
            // before the remote guard and without consulting the local filesystem.
            !(scheme.contains('.') && without_line_number(href) == Some(*scheme))
        });
    if scheme.is_some_and(|scheme| !scheme.eq_ignore_ascii_case("file")) {
        return LinkTarget::External;
    }
    // rsync 只镜像会话数据。远程正文路径不能展开本机 HOME,也不能探测本机。
    if remote {
        return LinkTarget::Remote;
    }
    // 盘符/UNC 字面路径只在非 Windows 平台无意义;Windows 上继续按会话给出的
    // 绝对路径解析,不因语法形态直接判不可用。控制字符在任何平台都拒绝。
    if (windows && !cfg!(target_os = "windows")) || href.chars().any(char::is_control) {
        return LinkTarget::Unavailable;
    }
    if scheme.is_some() {
        let Some(path) = file_uri_path(href) else {
            return LinkTarget::Unavailable;
        };
        if path.exists() {
            return LinkTarget::File(path);
        }
        return without_line_number(href)
            .and_then(file_uri_path)
            .filter(|path| path.is_file())
            .map_or(LinkTarget::Unavailable, LinkTarget::File);
    }

    let home = home_dir();
    if let Some(path) = existing_local_path(href, project_path, home.as_deref()) {
        return LinkTarget::File(path);
    }
    without_line_number(href)
        .and_then(|href| existing_local_path(href, project_path, home.as_deref()))
        .filter(|path| path.is_file())
        .map_or(LinkTarget::Unavailable, LinkTarget::File)
}

fn existing_local_path(href: &str, project_path: &str, home: Option<&Path>) -> Option<PathBuf> {
    // 裸路径先按原字面查找,保留真实文件名里的 %, #, ? 等字符。
    if let Some(path) = local_path(href, project_path, home).filter(|p| p.exists()) {
        return Some(path);
    }
    // Markdown href 也可能编码了空格/中文。只解码一次,不把失败的文件路径
    // 回退为 open_url,也不猜测缺失的 file URI authority。
    if href.contains('%') {
        if let Ok(decoded) = percent_decode_str(href).decode_utf8() {
            return local_path(&decoded, project_path, home).filter(|p| p.exists());
        }
    }
    None
}

fn without_line_number(href: &str) -> Option<&str> {
    // 完整文件名不存在时才尝试 :行号。先于百分号解码,避免把文件名里的
    // %3A 误当定位符;Finder 只选中文件,不负责跳转到该行。
    let (path, line) = href.rsplit_once(':')?;
    (!path.is_empty()
        && line.bytes().all(|byte| byte.is_ascii_digit())
        && line.parse::<usize>().is_ok_and(|line| line > 0))
    .then_some(path)
}

fn url_scheme(href: &str) -> Option<&str> {
    let (scheme, _) = href.split_once(':')?;
    let mut bytes = scheme.bytes();
    (bytes.next()?.is_ascii_alphabetic()
        && bytes.all(|b| b.is_ascii_alphanumeric() || matches!(b, b'+' | b'-' | b'.')))
    .then_some(scheme)
}

fn windows_path(path: &str) -> bool {
    let bytes = path.as_bytes();
    path.starts_with("\\\\")
        || (bytes.len() >= 2
            && bytes[0].is_ascii_alphabetic()
            && bytes[1] == b':'
            && (bytes.len() == 2
                || bytes[2] == b'\\'
                || (bytes[2] == b'/' && bytes.get(3) != Some(&b'/'))))
}

fn file_uri_path(href: &str) -> Option<PathBuf> {
    // file:relative 和反斜杠纠正不在本轮范围,不让宽松 URL 解析猜成本机路径。
    if !href.split_once(':')?.1.starts_with('/') || href.contains('\\') {
        return None;
    }
    let url = Url::parse(href).ok()?;
    if url.host_str().is_some_and(|host| host != "localhost")
        || url.query().is_some()
        || url.fragment().is_some()
    {
        return None;
    }
    let path = url.to_file_path().ok()?;
    let text = path.to_str()?;
    if !path.is_absolute()
        || text.starts_with("//")
        || (windows_path(text.trim_start_matches('/')) && !cfg!(target_os = "windows"))
    {
        return None;
    }
    Some(path)
}

fn local_path(href: &str, project_path: &str, home: Option<&Path>) -> Option<PathBuf> {
    if href.is_empty()
        || href.starts_with(['#', '?'])
        || href.starts_with("//")
        || (windows_path(href) && !cfg!(target_os = "windows"))
        || href.chars().any(char::is_control)
    {
        return None;
    }
    let path = if href == "~" {
        home?.to_path_buf()
    } else if let Some(relative) = href.strip_prefix("~/") {
        home?.join(relative.trim_start_matches('/'))
    } else if href.starts_with('~') {
        return None;
    } else if Path::new(href).is_absolute() {
        PathBuf::from(href)
    } else {
        let project = Path::new(project_path);
        if !project.is_absolute() || !project.is_dir() {
            return None;
        }
        project.join(href)
    };
    path.is_absolute().then_some(path)
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::AppContext as _;
    use std::fs;

    #[test]
    fn linkify_bare_paths_with_line_numbers() {
        let linked = linkify_session_paths("见 DESIGN.md:198 和 models.rs:484、src/foo.rs:12。");
        assert_eq!(
            linked,
            "见 [DESIGN.md:198](<DESIGN.md:198>) 和 [models.rs:484](<models.rs:484>)、[src/foo.rs:12](<src/foo.rs:12>)。"
        );
    }

    #[test]
    fn linkify_leaves_code_links_urls_and_prose_alone() {
        let text = "见 `src/a.rs:1`，以及 [DESIGN.md:198](<other.md>)。\n```\nlet x = models.rs:484;\n```\nhttps://example.com/a.rs v0.5.2 e.g Node.js Cargo.toml";
        assert_eq!(linkify_session_paths(text), text);
        assert!(matches!(linkify_session_paths(text), Cow::Borrowed(_)));
        // 缩进代码块、引用定义
        assert_eq!(
            linkify_session_paths("    models.rs:484\n"),
            "    models.rs:484\n"
        );
        assert_eq!(
            linkify_session_paths("[ref]: DESIGN.md:198\n"),
            "[ref]: DESIGN.md:198\n"
        );
    }

    #[test]
    fn linkify_escapes_label_markdown_and_normalizes_windows_href() {
        let linked = linkify_session_paths("改了 src/my_file.rs:12");
        assert_eq!(linked, "改了 [src/my\\_file.rs:12](<src/my_file.rs:12>)");
        let tokens = find_path_tokens(r"C:\work\src\a.rs:12");
        assert_eq!(tokens.len(), 1);
        assert_eq!(tokens[0].href, "C:/work/src/a.rs:12");
        assert_eq!(tokens[0].line, Some(12));
        // 路径内部的 `\.` 不是 Markdown 转义，UNC 的反斜杠语义也不能丢。
        let dotted = find_path_tokens(r"C:\work\.cargo\config.toml:3");
        assert_eq!(dotted.len(), 1);
        assert_eq!(dotted[0].href, "C:/work/.cargo/config.toml:3");
        let unc = find_path_tokens(r"\\server\share\a.rs:7");
        assert_eq!(unc.len(), 1);
        assert_eq!(unc[0].href, "%5C%5Cserver%5Cshare%5Ca.rs:7");
        assert_eq!(unc[0].line, Some(7));
    }

    #[test]
    fn linkify_does_not_nest_into_existing_link_destination() {
        let text = "见 [设计说明](<DESIGN.md:198>) 与 ![图](img.png)。";
        assert_eq!(linkify_session_paths(text), text);
    }

    #[test]
    fn session_path_chips_dedupe_and_limit() {
        let chips = session_path_chips("a.rs:1 a.rs:1 src/b.rs:2 src/c.rs:3", 2);
        assert_eq!(chips.len(), 2);
        assert_eq!(chips[0], ("a.rs:1".into(), "a.rs:1".into()));
        assert_eq!(chips[1], ("src/b.rs:2".into(), "src/b.rs:2".into()));
    }

    #[test]
    fn linkify_relative_paths_without_line_numbers_but_not_bare_words() {
        assert_eq!(
            linkify_session_paths("见 src/foo.rs 与 DESIGN.md"),
            "见 [src/foo.rs](<src/foo.rs>) 与 DESIGN.md"
        );
    }

    #[test]
    fn local_files_directories_and_encoded_links() {
        let temp = tempfile::tempdir().unwrap();
        let project = temp.path().join("OpenSurge for Mac");
        let file = project.join("internal/controlapi/mihomo_recovery.go");
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        fs::write(&file, "package controlapi\n").unwrap();
        let project_text = project.to_str().unwrap();
        let file_text = file.to_str().unwrap();
        let file_url = Url::from_file_path(&file).unwrap();
        for href in [
            file_text.to_owned(),
            file_text.replace(' ', "%20"),
            file_url.to_string(),
            format!("file:{}", file_url.path()),
            format!("FILE://localhost{}", file_url.path()),
            "internal/controlapi/mihomo_recovery.go".into(),
            "./internal/controlapi/mihomo_recovery.go".into(),
            "../OpenSurge for Mac/internal/controlapi/mihomo_recovery.go".into(),
            "~/OpenSurge for Mac/internal/controlapi/mihomo_recovery.go".into(),
        ] {
            let target = resolve_link(&href, false, project_text, || Some(temp.path().into()));
            let LinkTarget::File(path) = target else {
                panic!("{href:?}: {target:?}");
            };
            assert_eq!(path.canonicalize().unwrap(), file.canonicalize().unwrap());
        }
        assert_eq!(
            resolve_link(project_text, false, "", || None),
            LinkTarget::File(project)
        );
    }

    #[test]
    fn line_number_links_resolve_to_existing_files() {
        let temp = tempfile::tempdir().unwrap();
        let project = temp.path().join("Hindsight with spaces");
        fs::create_dir_all(project.join("src")).unwrap();
        for (name, line) in [("markdown_links.rs", 11), ("workbench.rs", 7955)] {
            let file = project.join("src").join(name);
            fs::write(&file, "").unwrap();
            for href in [
                format!("{}:{line}", file.display()),
                format!("{}:{line}", file.to_str().unwrap().replace(' ', "%20")),
                format!("{}:{line}", Url::from_file_path(&file).unwrap()),
                format!("src/{name}:{line}"),
                format!("./src/{name}:{line}"),
                format!("~/Hindsight with spaces/src/{name}:{line}"),
            ] {
                let target = resolve_link(&href, false, project.to_str().unwrap(), || {
                    Some(temp.path().into())
                });
                let LinkTarget::File(path) = target else {
                    panic!("{href:?}: {target:?}");
                };
                assert_eq!(path.canonicalize().unwrap(), file.canonicalize().unwrap());
            }
        }
    }

    #[test]
    fn bare_filename_line_links_use_the_session_project() {
        let temp = tempfile::tempdir().unwrap();
        let project = temp.path().to_str().unwrap();
        let file = temp.path().join("main.rs");
        fs::write(&file, "").unwrap();
        assert_eq!(
            resolve_link("main.rs:11", false, project, || None),
            LinkTarget::File(file)
        );
        // A literal filename containing the suffix still takes precedence.
        // Windows filenames cannot contain ':', so skip that case there.
        if !cfg!(target_os = "windows") {
            let literal = temp.path().join("main.rs:11");
            fs::write(&literal, "").unwrap();
            assert_eq!(
                resolve_link("main.rs:11", false, project, || None),
                LinkTarget::File(literal)
            );
        }
        for (href, project) in [("missing.rs:11", project), ("main.rs:11", "")] {
            assert_eq!(
                resolve_link(href, false, project, || None),
                LinkTarget::Unavailable
            );
        }
    }

    #[test]
    fn line_numbers_preserve_literal_names_and_require_a_file() {
        let temp = tempfile::tempdir().unwrap();
        let file = temp.path().join("source file.rs");
        // 即使去掉行号后两种拼法都存在,完整的解码文件名也优先。
        fs::write(&file, "").unwrap();
        fs::write(temp.path().join("source%20file.rs"), "").unwrap();
        // Windows filenames cannot contain ':', so the literal-name case is POSIX-only.
        if !cfg!(target_os = "windows") {
            let literal = temp.path().join("source file.rs:11");
            fs::write(&literal, "").unwrap();
            for href in [
                literal.to_str().unwrap().to_owned(),
                literal.to_str().unwrap().replace(' ', "%20"),
                Url::from_file_path(&literal).unwrap().to_string(),
            ] {
                assert_eq!(
                    resolve_link(&href, false, "", || None),
                    LinkTarget::File(literal.clone())
                );
            }
        }
        for suffix in [":0", ":+11", ":-11", ":line11", "%3A12", ":11#fragment"] {
            for base in [
                file.to_str().unwrap().to_owned(),
                Url::from_file_path(&file).unwrap().to_string(),
            ] {
                let href = format!("{base}{suffix}");
                assert_eq!(
                    resolve_link(&href, false, "", || None),
                    LinkTarget::Unavailable,
                    "{href}"
                );
            }
        }
        assert_eq!(
            resolve_link(&format!("{}:11", temp.path().display()), false, "", || None),
            LinkTarget::Unavailable
        );
    }

    #[test]
    fn filenames_are_not_reinterpreted_or_decoded_twice() {
        let temp = tempfile::tempdir().unwrap();
        let assert_literal_name = |name: &str| {
            let path = temp.path().join(name);
            fs::write(&path, "").unwrap();
            for href in [
                path.to_str().unwrap().to_owned(),
                Url::from_file_path(&path).unwrap().to_string(),
            ] {
                assert_eq!(
                    resolve_link(&href, false, "", || None),
                    LinkTarget::File(path.clone())
                );
            }
        };
        for name in [
            "中文 #1%.md",
            "literal%20space.md",
            "literal space.md",
            "name#L42",
        ] {
            assert_literal_name(name);
        }
        // Windows filenames cannot contain ':', so skip that literal-name case.
        if !cfg!(target_os = "windows") {
            assert_literal_name("name:42");
        }
        fs::write(temp.path().join("once decoded.md"), "").unwrap();
        assert_eq!(
            resolve_link(
                "once%2520decoded.md",
                false,
                temp.path().to_str().unwrap(),
                || None
            ),
            LinkTarget::Unavailable
        );
    }

    #[test]
    fn remote_paths_never_resolve_against_this_mac() {
        let temp = tempfile::tempdir().unwrap();
        let file = temp.path().join("exists.md");
        fs::write(&file, "").unwrap();
        let with_line = format!("{}:11", file.display());
        for href in [
            file.to_str().unwrap(),
            &with_line,
            "~/exists.md",
            "~/exists.md:11",
            "exists.md",
            "exists.md:11",
            "./exists.md:11",
            "file:///tmp/exists.md",
            "file:///tmp/exists.md:11",
            "C:/work/a.rs",
        ] {
            assert_eq!(
                resolve_link(href, true, temp.path().to_str().unwrap(), || panic!(
                    "remote path requested local HOME"
                )),
                LinkTarget::Remote
            );
        }
    }

    #[test]
    fn invalid_or_unavailable_paths_never_become_external_urls() {
        let temp = tempfile::tempdir().unwrap();
        for href in [
            "/hindsight-link-test-missing/a.rs",
            "/hindsight-link-test-missing/a.rs:11",
            "missing.rs",
            "file:relative.rs",
            "file://Users/example/a.rs",
            "file://server/share/a.rs",
            "file://server/share/a.rs:11",
            "file:///C:/work/a.rs",
            "C:/work/a.rs",
            r"C:\work\a.rs",
            r"\\server\share\a.rs",
            "//server/share/a.rs",
            "file:///tmp/a.rs?x=1",
            "file:///tmp/a.rs#L42",
            "file:///tmp/a%00.rs",
            "~someone/a.rs",
        ] {
            assert_eq!(
                resolve_link(href, false, temp.path().to_str().unwrap(), || None),
                LinkTarget::Unavailable,
                "{href}"
            );
        }
        // 即使当前工作目录中确有 Cargo.toml,也不能在会话基准缺席时使用 cwd。
        assert_eq!(
            resolve_link("Cargo.toml", false, "", || None),
            LinkTarget::Unavailable
        );
        assert_eq!(
            resolve_link("Cargo.toml", false, ".", || None),
            LinkTarget::Unavailable
        );
    }

    #[test]
    fn external_schemes_and_anchors_keep_their_own_meaning() {
        for remote in [false, true] {
            for href in [
                "https://example.com/a%20b?q=1#x",
                "http://example.com",
                "mailto:a@example.com",
                "vscode://file/tmp/a.rs",
                "vscode://file/tmp/a.rs:11",
                "https://example.com/a.rs:11",
                "custom+app:value",
                "custom+app:11",
                "org.example://open/main.rs:11",
                "x://example.com",
            ] {
                assert_eq!(
                    resolve_link(href, remote, "", || panic!("URL requested local HOME")),
                    LinkTarget::External
                );
            }
            for href in ["", "#section"] {
                assert_eq!(resolve_link(href, remote, "", || None), LinkTarget::Ignore);
            }
        }
    }

    #[test]
    #[cfg(target_os = "windows")]
    fn windows_drive_paths_resolve_to_real_files() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path().join("Hindsight with spaces");
        fs::create_dir_all(&dir).unwrap();
        let file = dir.join("note.md");
        fs::write(&file, "").unwrap();
        let native = file.to_str().unwrap().to_owned();
        // tempfile lives under a drive letter on Windows: exercise that branch.
        assert!(windows_path(&native), "{native:?} is not a drive path");
        let forward = native.replace('\\', "/");
        let file_url = Url::from_file_path(&file).unwrap().to_string();
        for href in [&native, &forward, &file_url] {
            let target = resolve_link(href, false, "", || None);
            let LinkTarget::File(path) = target else {
                panic!("{href:?}: {target:?}");
            };
            assert_eq!(path.canonicalize().unwrap(), file.canonicalize().unwrap());
        }
        // 盘符与 UNC 字面形态在 Windows 上不再被直接拒绝,而是交给本地路径解析。
        for href in [native, forward, r"\\server\share\a.rs".to_owned()] {
            assert!(local_path(&href, "", None).is_some(), "{href}");
        }
    }

    #[test]
    #[cfg(target_os = "windows")]
    fn windows_path_line_links_resolve_to_the_file() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path().join("with spaces");
        fs::create_dir_all(&dir).unwrap();
        let file = dir.join("main.rs");
        fs::write(&file, "").unwrap();
        let native = file.to_str().unwrap().to_owned();
        assert!(windows_path(&native));
        let forward = native.replace('\\', "/");
        for href in [
            format!("{native}:11"),
            format!("{forward}:11"),
            format!("{}:11", Url::from_file_path(&file).unwrap()),
            format!("{}:11", file.to_str().unwrap().replace(' ', "%20")),
        ] {
            let target = resolve_link(&href, false, "", || None);
            let LinkTarget::File(path) = target else {
                panic!("{href:?}: {target:?}");
            };
            assert_eq!(path.canonicalize().unwrap(), file.canonicalize().unwrap());
        }
    }

    #[test]
    #[cfg(target_os = "windows")]
    fn windows_missing_drive_paths_stay_unavailable() {
        let temp = tempfile::tempdir().unwrap();
        let missing = temp.path().join("definitely-missing.rs");
        let native = missing.to_str().unwrap().to_owned();
        assert!(windows_path(&native));
        let forward = native.replace('\\', "/");
        for href in [
            native.clone(),
            forward.clone(),
            format!("{native}:11"),
            format!("{forward}:11"),
            Url::from_file_path(&missing).unwrap().to_string(),
            r"\\server\share\definitely-missing.rs".to_owned(),
        ] {
            assert_eq!(
                resolve_link(&href, false, temp.path().to_str().unwrap(), || None),
                LinkTarget::Unavailable,
                "{href}"
            );
        }
    }

    struct LinkView {
        href: String,
        host: &'static str,
    }

    impl gpui::Render for LinkView {
        fn render(
            &mut self,
            _: &mut gpui::Window,
            _: &mut gpui::Context<Self>,
        ) -> impl gpui::IntoElement {
            use gpui::{ParentElement as _, Styled as _};
            gpui::div().w(gpui::px(360.)).child(with_session_links(
                TextView::markdown("test-link", format!("[example link](<{}>)", self.href))
                    .selectable(true),
                self.host,
                "",
            ))
        }
    }

    #[gpui::test]
    fn missing_file_click_is_handled_in_hindsight(cx: &mut gpui::TestAppContext) {
        use gpui::{point, px, Modifiers};
        use gpui_component::Root;
        cx.update(gpui_component::init);
        let (root, cx) = cx.add_window_view(|window, cx| {
            let view = cx.new(|_| LinkView {
                href: "/hindsight-link-test-missing/OpenSurge for Mac/a.go".into(),
                host: "",
            });
            Root::new(view, window, cx)
        });
        cx.run_until_parked();
        cx.update(|window, cx| {
            let _ = window.draw(cx);
        });
        let notifications = root.read_with(cx, |root, _| root.notification.clone());
        cx.simulate_mouse_down(
            point(px(15.), px(12.)),
            MouseButton::Right,
            Modifiers::default(),
        );
        cx.simulate_mouse_up(
            point(px(15.), px(12.)),
            MouseButton::Right,
            Modifiers::default(),
        );
        assert!(notifications.read_with(cx, |list, _| list.notifications().is_empty()));
        assert_eq!(cx.opened_url(), None);
        cx.simulate_click(point(px(15.), px(12.)), Modifiers::default());
        assert_eq!(
            notifications.read_with(cx, |list, _| list.notifications().len()),
            1
        );
        assert_eq!(cx.opened_url(), None);
    }

    #[gpui::test]
    #[allow(deprecated)]
    fn external_links_preserve_selection_and_middle_click(cx: &mut gpui::TestAppContext) {
        use gpui::{point, px, Modifiers};
        use gpui_component::Root;
        let href = "https://example.com/a%20b?q=1#anchor";
        cx.update(gpui_component::init);
        let (_, cx) = cx.add_window_view(|window, cx| {
            let view = cx.new(|_| LinkView {
                href: href.into(),
                host: "remote-host",
            });
            Root::new(view, window, cx)
        });
        cx.run_until_parked();
        cx.update(|window, cx| {
            let _ = window.draw(cx);
        });
        cx.simulate_mouse_down(
            point(px(5.), px(12.)),
            MouseButton::Left,
            Modifiers::default(),
        );
        cx.simulate_mouse_move(
            point(px(65.), px(12.)),
            Some(MouseButton::Left),
            Modifiers::default(),
        );
        cx.simulate_mouse_up(
            point(px(65.), px(12.)),
            MouseButton::Left,
            Modifiers::default(),
        );
        assert_eq!(cx.opened_url(), None);
        assert!(!cx.update(|window, cx| window.selected_text(cx)).is_empty());
        // 点空白处取消选区后,中键仍按组件原来的规则打开外链。
        cx.simulate_click(point(px(300.), px(100.)), Modifiers::default());
        cx.update(|window, cx| {
            let _ = window.draw(cx);
        });
        cx.simulate_mouse_down(
            point(px(15.), px(12.)),
            MouseButton::Middle,
            Modifiers::default(),
        );
        cx.simulate_mouse_up(
            point(px(15.), px(12.)),
            MouseButton::Middle,
            Modifiers::default(),
        );
        assert_eq!(cx.opened_url().as_deref(), Some(href));
    }
}
