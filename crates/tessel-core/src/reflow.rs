//! 修复"断行"：PDF / CAJ 阅读器、终端里的 AI 编程助手（Claude Code、Gemini CLI……）
//! 按显示宽度把一段话折成了很多行，复制出来每行末尾都是真正的换行，终端里还多出行首缩进。
//!
//! 判断方法：一行之所以在这里断开，是因为下一行开头的词放不下了。用整段文字里最宽的一行
//! 近似折行宽度：下一个词明明放得下却换了行的，是原文本来就有的换行（保留）；放不下的是折行（合并）。
//! 列表、标题、引用、表格、代码块和缩进层次保留不动。
//!
//! 输出统一用 `\n` 换行。

use crate::transform::{is_cjk, is_cjk_punct};

/// 文字来自哪里：两种来源折行的方式不一样
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Source {
    /// PDF、CAJ 阅读器：比例字体，行宽只能大致估计；英文单词可能在行尾用连字符断开
    Document,
    /// 终端：等宽字体按列折行，续行和上一行对齐，整段带着相同的缩进
    Terminal,
}

/// 终端程序（exe 文件名，不含扩展名，小写）
const TERMINALS: &[&str] = &[
    "windowsterminal",
    "openconsole",
    "conhost",
    "wezterm-gui",
    "alacritty",
    "mintty",
    "hyper",
    "tabby",
    "warp",
    "rio",
    "ghostty",
    "conemu",
    "conemu64",
    "terminus",
    "mobaxterm",
    "xshell",
    "putty",
    "kitty",
    "securecrt",
    "termius",
    "electerm",
    "windterm",
];

/// 名字里不带 "pdf" 的 PDF / 文献阅读器（exe 文件名开头，小写）
const DOCUMENT_READERS: &[&str] = &[
    "acrord32",
    "acrobat",
    "foxit",
    "cajviewer",
    "zotero",
    "okular",
];

/// 按来源程序的 exe（文件名或完整路径）判断：PDF 阅读器、终端以外返回 `None`。
/// VS Code 等编辑器里的终端和编辑区是同一个程序，分不出来，不自动处理
pub fn source_of_app(exe: &str) -> Option<Source> {
    let name = exe
        .rsplit(['\\', '/'])
        .next()
        .unwrap_or(exe)
        .to_ascii_lowercase();
    let stem = name.strip_suffix(".exe").unwrap_or(&name);
    if TERMINALS.contains(&stem) {
        Some(Source::Terminal)
    } else if stem.contains("pdf") || DOCUMENT_READERS.iter().any(|r| stem.starts_with(r)) {
        Some(Source::Document)
    } else {
        None
    }
}

/// 修复的结果
#[derive(Clone, Debug, PartialEq)]
pub struct Reflowed {
    pub text: String,
    /// 合并了几处折行
    pub joins: usize,
    /// 估计的折行宽度（列数，中文算两列）
    width: usize,
    /// 看起来是终端里 AI 助手的输出（有 ⏺ 之类的消息标记，或整段统一缩进）
    agent_like: bool,
}

/// 复制时自动修复：只在比较有把握时返回结果（确实合并了折行；终端里只处理 AI 助手的输出，
/// 普通命令的输出——文件列表、日志——不动）
pub fn auto(text: &str, source: Source) -> Option<String> {
    /// 太窄的不像折过行的正文（表格的一列、几个短词）
    const MIN_WIDTH: usize = 30;
    if text.len() > 200_000 {
        return None;
    }
    let r = reflow(text, source);
    let confident =
        r.joins > 0 && r.width >= MIN_WIDTH && (source == Source::Document || r.agent_like);
    confident.then_some(r.text)
}

/// 手动修复（动作菜单）：自己判断像终端输出还是像文档
pub fn fix(text: &str) -> String {
    let terminal = reflow(text, Source::Terminal);
    if terminal.agent_like {
        terminal.text
    } else {
        reflow(text, Source::Document).text
    }
}

/// 终端里 AI 助手每条消息开头的标记（Claude Code 是 ⏺，有的字体显示成 ●；Gemini CLI 是 ✦）
const AGENT_MARKERS: [char; 3] = ['⏺', '●', '✦'];

struct Line {
    /// 行首缩进的宽度
    indent: usize,
    /// 原来的行首空白（不需要去掉公共缩进时原样保留，比如中文段首的全角空格）
    lead: String,
    /// 行首多出来的、不算缩进的空格（见下面 Ink 的折行方式），算宽度时要算上
    pad: usize,
    /// 消息标记已从正文移走，仍要保留消息之间的换行
    starts_message: bool,
    body: String,
}

impl Line {
    fn width(&self) -> usize {
        self.indent + self.pad + width(&self.body)
    }
}

pub fn reflow(text: &str, source: Source) -> Reflowed {
    let text = text.replace("\r\n", "\n").replace('\u{00A0}', " ");
    let mut agent_like = false;
    let mut lines: Vec<Line> = text
        .split(['\n', '\r'])
        .map(|raw| {
            let raw = raw.trim_end();
            let body = raw.trim_start();
            let lead = &raw[..raw.len() - body.len()];
            let mut line = Line {
                indent: width_ws(lead),
                lead: lead.to_string(),
                pad: 0,
                starts_message: false,
                body: body.to_string(),
            };
            // "⏺ 文字"：标记换成同样宽的空白，正文和下面的续行对齐
            if source == Source::Terminal
                && line.indent < 2
                && let Some(rest) = body.strip_prefix(AGENT_MARKERS)
                && (rest.is_empty() || rest.starts_with(' '))
            {
                let text = rest.trim_start();
                line.indent += 1 + (rest.len() - text.len());
                line.starts_message = true;
                line.body = text.to_string();
                line.lead = " ".repeat(line.indent);
                agent_like = true;
            }
            line
        })
        .collect();

    // 终端选区的首行可能没选到缩进。文档要算上首行，否则下一段的段首缩进会被当成公共缩进。
    let common = lines
        .iter()
        .skip(usize::from(source == Source::Terminal))
        .filter(|l| !l.body.is_empty())
        .map(|l| l.indent)
        .min()
        .or_else(|| lines.first().map(|l| l.indent))
        .unwrap_or(0);
    // 终端用半角空格缩进，中文段首的全角空格不算助手输出的特征。
    if common >= 2 && lines.iter().skip(1).any(|l| l.lead.starts_with("  ")) {
        agent_like = true;
    }
    if common > 0 {
        for l in &mut lines {
            l.indent = l.indent.saturating_sub(common);
            l.lead = " ".repeat(l.indent);
        }
    }

    // 折行宽度：最宽的一行。代码块、表格、边框占满整行宽，不参与估计
    let mut in_fence = false;
    let mut width_of = 0;
    for l in &lines {
        let fence = is_fence(&l.body);
        if !in_fence && !fence && !is_frame(&l.body) && !l.body.starts_with('|') {
            width_of = width_of.max(l.width());
        }
        if fence {
            in_fence = !in_fence;
        }
    }
    let w = width_of;

    // 终端：上一行正好占满整行时，Ink 把分隔的空格放到了下一行开头，缩进多出一格
    if source == Source::Terminal {
        let full: Vec<bool> = lines.iter().map(|l| l.width() >= w).collect();
        for i in 1..lines.len() {
            let (before, after) = lines.split_at_mut(i);
            let (prev, cur) = (&before[i - 1], &mut after[0]);
            let continued_at = prev.indent + list_marker(&prev.body).unwrap_or(0);
            if full[i - 1]
                && !cur.body.is_empty()
                && (cur.indent == prev.indent + 1 || cur.indent == continued_at + 1)
            {
                cur.indent -= 1;
                cur.pad = 1;
                cur.lead = " ".repeat(cur.indent);
            }
        }
    }

    let mut out: Vec<String> = Vec::with_capacity(lines.len());
    let mut joins = 0;
    let mut in_fence = false;
    for (i, line) in lines.iter().enumerate() {
        let fence = is_fence(&line.body);
        let join = !in_fence
            && !fence
            && i > 0
            && joinable(&lines[i - 1], line, w, source)
            && out.last().is_some();
        match out.last_mut() {
            Some(tail) if join => {
                append(tail, &lines[i - 1], line, w, source);
                joins += 1;
            }
            _ => out.push(format!("{}{}", line.lead, line.body)),
        }
        if fence {
            in_fence = !in_fence;
        }
    }
    // 去掉首尾空行
    while out.last().is_some_and(|l| l.is_empty()) {
        out.pop();
    }
    let start = out.iter().position(|l| !l.is_empty()).unwrap_or(out.len());
    Reflowed {
        text: out[start..].join("\n"),
        joins,
        width: w,
        agent_like,
    }
}

/// 上一行和这一行之间的换行是不是折行
fn joinable(prev: &Line, cur: &Line, w: usize, source: Source) -> bool {
    if prev.body.is_empty() || cur.body.is_empty() {
        return false;
    }
    // 新的一块：列表项、标题、引用、表格、边框、命令提示符……
    if cur.starts_message || starts_block(&cur.body) {
        return false;
    }
    // 上一行自成一行：标题、代码块结束标记、表格行、边框
    if is_heading(&prev.body)
        || is_fence(&prev.body)
        || prev.body.starts_with('|')
        || is_frame(&prev.body)
    {
        return false;
    }
    // 续行和上一行的正文对齐（列表项的续行缩进到列表符号之后）
    let continued_at = prev.indent + list_marker(&prev.body).unwrap_or(0);
    match source {
        // 终端：缩进必须对齐，缩进不同说明是另一层内容（代码、子列表）。
        // 列表项的续行有的程序对齐到符号之后，有的和符号对齐
        Source::Terminal => {
            let aligned = cur.indent == continued_at || cur.indent == prev.indent;
            if !aligned || looks_like_code(&prev.body, &cur.body) {
                return false;
            }
        }
        // 文档：缩进更多的是新段落的首行缩进
        Source::Document => {
            if cur.indent > continued_at {
                return false;
            }
        }
    }
    let next_word = first_word(&cur.body, source);
    let needed = prev.width() + 1 + next_word;
    match source {
        Source::Terminal => needed > w,
        // 比例字体：按字数估计的宽度有误差，留出余量
        Source::Document => needed * 100 > w * 85,
    }
}

/// 把这一行接到上一行（`tail`）后面
fn append(tail: &mut String, prev: &Line, cur: &Line, w: usize, source: Source) {
    let next = cur.body.as_str();
    let (Some(a), Some(b)) = (tail.chars().last(), next.chars().next()) else {
        tail.push_str(next);
        return;
    };
    // 英文单词在行尾用连字符断开："exam-" + "ple" → "example"
    if source == Source::Document
        && a == '-'
        && b.is_ascii_lowercase()
        && tail
            .chars()
            .rev()
            .nth(1)
            .is_some_and(|c| c.is_ascii_alphabetic())
    {
        tail.pop();
        tail.push_str(next);
        return;
    }
    // 行首多出的那个空格就是原文里的空格
    let glued = cur.pad == 0
        && ((is_cjk(a) && is_cjk(b))
            || is_cjk_punct(a)
            || is_cjk_punct(b)
            // 终端里比一整行还长的词（长链接、路径）被硬切开了：接回去，不加空格。
            // 硬切开的那一行一定是占满的。中英文交界处分不清原来有没有空格，按有空格处理
            || (source == Source::Terminal
                && !is_cjk(a)
                && !is_cjk(b)
                && prev.width() >= w
                && width(last_token(&prev.body)) + first_word(next, source)
                    > w.saturating_sub(cur.indent)));
    if !glued {
        tail.push(' ');
    }
    tail.push_str(next);
}

/// 下一行开头那个"词"的宽度：终端按空格折行，一串不带空格的中文也算一个词；
/// 文档里中文可以在任意两个字之间折行，只算第一个字
fn first_word(body: &str, source: Source) -> usize {
    match source {
        Source::Terminal => width(body.split_whitespace().next().unwrap_or("")),
        Source::Document => match body.chars().next() {
            Some(c) if is_cjk(c) => char_width(c),
            _ => body
                .chars()
                .take_while(|c| !c.is_whitespace() && !is_cjk(*c))
                .map(char_width)
                .sum(),
        },
    }
}

fn last_token(body: &str) -> &str {
    body.rsplit(char::is_whitespace).next().unwrap_or(body)
}

/// Markdown 标题："# 标题"、"## 标题"（"#queue" 这种是链接的一部分、话题标签）
fn is_heading(body: &str) -> bool {
    let rest = body.trim_start_matches('#');
    rest.len() < body.len() && (rest.is_empty() || rest.starts_with(' '))
}

fn is_fence(body: &str) -> bool {
    body.starts_with("```") || body.starts_with("~~~")
}

/// 边框、树形线（终端界面的框、工具输出的 ⎿）
fn is_frame(body: &str) -> bool {
    body.chars()
        .next()
        .is_some_and(|c| matches!(c, '\u{2500}'..='\u{259F}' | '⎿' | '⎡' | '⎣'))
}

/// 这一行开始了新的一块，不接到上一行后面
fn starts_block(body: &str) -> bool {
    list_marker(body).is_some()
        || is_fence(body)
        || is_frame(body)
        || is_heading(body)
        || body.starts_with(['>', '|'])
        || body.starts_with("$ ")
        || (body.starts_with("PS ") && body.contains('>'))
        || body.starts_with(AGENT_MARKERS)
}

/// 列表符号（含后面的空格）的宽度：`- ` `* ` `• ` `1. ` `2) ` `3、` `(4)` `（5）` `[6]` `①` `一、`
fn list_marker(body: &str) -> Option<usize> {
    let spaces_after = |rest: &str| rest.len() - rest.trim_start().len();
    let mut chars = body.chars();
    let first = chars.next()?;
    let rest = chars.as_str();
    if matches!(first, '-' | '*' | '+' | '•' | '·' | '◦' | '▪' | '–') {
        return (rest.starts_with(' ') && !rest.trim().is_empty()).then(|| 1 + spaces_after(rest));
    }
    if matches!(first, '\u{2460}'..='\u{2473}') {
        return Some(2 + spaces_after(rest));
    }
    // 1. 2) 3、 a.
    let digits = body.bytes().take_while(u8::is_ascii_digit).count();
    if (1..=3).contains(&digits) {
        let rest = &body[digits..];
        if let Some(after) = rest.strip_prefix(['.', ')']) {
            return (after.starts_with(' ')).then(|| digits + 1 + spaces_after(after));
        }
        if let Some(after) = rest.strip_prefix('、') {
            return Some(digits + 2 + spaces_after(after));
        }
        return None;
    }
    // (1) （1） [1] 【1】
    for (open, close) in [("(", ")"), ("（", "）"), ("[", "]"), ("【", "】")] {
        if let Some(inner) = body.strip_prefix(open)
            && let Some((num, after)) = inner.split_once(close)
            && (1..=3).contains(&num.len())
            && num.bytes().all(|b| b.is_ascii_digit())
        {
            return Some(width(open) + num.len() + width(close) + spaces_after(after));
        }
    }
    // 一、 二、
    let (num, after) = body.split_once('、')?;
    (!num.is_empty()
        && num.chars().count() <= 3
        && num.chars().all(|c| "一二三四五六七八九十".contains(c)))
    .then(|| width(num) + 2 + spaces_after(after))
}

/// 代码的行（终端里的代码不会折行，接起来就坏了）
fn looks_like_code(prev: &str, cur: &str) -> bool {
    prev.ends_with(['{', ';', '(', '[', '\\', '}']) || cur.starts_with(['}', ')', ']'])
}

fn char_width(c: char) -> usize {
    match c as u32 {
        0x0300..=0x036F | 0x200B..=0x200F | 0xFE00..=0xFE0F => 0,
        0x1100..=0x115F
        | 0x2E80..=0x303E
        | 0x3041..=0x33FF
        | 0x3400..=0x4DBF
        | 0x4E00..=0x9FFF
        | 0xA000..=0xA4CF
        | 0xAC00..=0xD7A3
        | 0xF900..=0xFAFF
        | 0xFE30..=0xFE4F
        | 0xFF00..=0xFF60
        | 0xFFE0..=0xFFE6
        | 0x1F300..=0x1F64F
        | 0x1F900..=0x1F9FF
        | 0x20000..=0x3FFFD => 2,
        _ => 1,
    }
}

/// 显示宽度：中文、全角字符算两列
fn width(s: &str) -> usize {
    s.chars().map(char_width).sum()
}

/// 行首空白的宽度（Tab 算 4 列）
fn width_ws(s: &str) -> usize {
    s.chars()
        .map(|c| if c == '\t' { 4 } else { char_width(c) })
        .sum()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn apps() {
        assert_eq!(
            source_of_app(
                r"C:\Program Files\WindowsApps\Microsoft.WindowsTerminal\WindowsTerminal.exe"
            ),
            Some(Source::Terminal)
        );
        assert_eq!(
            source_of_app("SumatraPDF-3.5.2-64.exe"),
            Some(Source::Document)
        );
        assert_eq!(source_of_app("AcroRd32.exe"), Some(Source::Document));
        assert_eq!(source_of_app("CAJViewer.exe"), Some(Source::Document));
        assert_eq!(source_of_app("FoxitPDFReader.exe"), Some(Source::Document));
        assert_eq!(source_of_app("Code.exe"), None);
        assert_eq!(source_of_app("chrome.exe"), None);
    }

    /// Claude Code 在 60 列宽的终端里：⏺ 开头、两格缩进、按空格折行
    #[test]
    fn claude_code_answer() {
        let copied = "\
⏺ The watcher thread records every copy and sends a command to
  the UI thread, which then shows a short hint at the bottom
  of the screen.

  Steps:
  - Open the popup with Alt+V and press Ctrl+K to see every
    action for the selected item.
  - Press Esc to close it.";
        let fixed = auto(copied, Source::Terminal).unwrap();
        assert_eq!(
            fixed,
            "\
The watcher thread records every copy and sends a command to the UI thread, which then shows a short hint at the bottom of the screen.

Steps:
- Open the popup with Alt+V and press Ctrl+K to see every action for the selected item.
- Press Esc to close it."
        );
    }

    #[test]
    fn terminal_chinese_and_long_link() {
        // 中文按显示宽度折行；超过一行的长链接被硬切开
        let copied = "  队列模式打开以后，之后复制的每一条内容都会自动排到粘贴队列的末
  尾，直到再次关闭为止。详细说明见 https://github.com/FarL1/tess
  el/blob/main/README.zh-CN.md#queue-mode 这一节。";
        let fixed = auto(copied, Source::Terminal).unwrap();
        assert_eq!(
            fixed,
            "队列模式打开以后，之后复制的每一条内容都会自动排到粘贴队列的末尾，直到再次关闭为止。详细说明见 https://github.com/FarL1/tessel/blob/main/README.zh-CN.md#queue-mode 这一节。"
        );
    }

    #[test]
    fn terminal_keeps_short_lines_and_code() {
        // 下一行开头的词放得下却换了行：原本就有的换行
        let copied = "  Done. Changed files:\n  src/main.rs\n  src/ui.rs\n  Run cargo test to check everything still passes";
        assert_eq!(auto(copied, Source::Terminal), None);
        // 代码：缩进不同、以 { ; 结尾的行不合并
        let code = "  fn main() {\n      let a = some_function_with_a_really_long_name(1, 2);\n      println!(\"{a}\");\n  }";
        assert_eq!(auto(code, Source::Terminal), None);
        // 普通命令的输出（没有 AI 助手的标记和统一缩进）不自动处理
        let ls = "-rw-r--r-- 1 user group 1234 Nov 30 10:00 file-one.txt\n-rw-r--r-- 1 user group 1234 Nov 30 10:00 file-two-longer.txt";
        assert_eq!(auto(ls, Source::Terminal), None);
    }

    #[test]
    fn terminal_keeps_separate_agent_messages() {
        let copied = "⏺ The first message fits on one line.\r\n⏺ A separate reply.";
        assert_eq!(auto(copied, Source::Terminal), None);
        assert_eq!(
            fix(copied),
            "The first message fits on one line.\nA separate reply."
        );
    }

    #[test]
    fn text_after_a_code_fence_stays_on_its_own_line() {
        for source in [Source::Terminal, Source::Document] {
            let copied = "  ```sh\n  echo hello\n  ```\n  https://example.com/some/long/path";
            assert_eq!(auto(copied, source), None, "{source:?}");
        }
    }

    #[test]
    fn pdf_keeps_indented_second_paragraph() {
        let copied = "这是从一份中文文档中复制的第一段文字。\r\n　　第二段另起一行。";
        assert_eq!(auto(copied, Source::Document), None);
        assert_eq!(fix(copied), copied.replace("\r\n", "\n"));
    }

    #[test]
    fn pdf_paragraphs() {
        let copied = "\
Clipboard managers keep a history of everything the user copies, so that
earlier items can be pasted again. Existing tools are slow to open and hard
to search when the history grows large.
1 Introduction
We present a native clipboard manager that opens in under twenty milli-
seconds and searches thousands of items as the user types.";
        let fixed = auto(copied, Source::Document).unwrap();
        assert_eq!(
            fixed,
            "\
Clipboard managers keep a history of everything the user copies, so that earlier items can be pasted again. Existing tools are slow to open and hard to search when the history grows large.
1 Introduction
We present a native clipboard manager that opens in under twenty milliseconds and searches thousands of items as the user types."
        );
    }

    #[test]
    fn pdf_chinese() {
        let copied = "剪贴板管理器会记录用户复制过的每一条内容，方便之后再次粘贴。现有的\n工具打开慢，历史多了以后也很难搜索。\n　　本文介绍一个原生的剪贴板管理器，它在二十毫秒内打开，并且可以在\n输入的同时搜索上千条记录。";
        let fixed = auto(copied, Source::Document).unwrap();
        assert_eq!(
            fixed,
            "剪贴板管理器会记录用户复制过的每一条内容，方便之后再次粘贴。现有的工具打开慢，历史多了以后也很难搜索。\n　　本文介绍一个原生的剪贴板管理器，它在二十毫秒内打开，并且可以在输入的同时搜索上千条记录。"
        );
    }

    #[test]
    fn short_or_unwrapped_text_left_alone() {
        assert_eq!(
            auto("张三\n13800001111\n北京市海淀区", Source::Document),
            None
        );
        assert_eq!(auto("one line only", Source::Document), None);
        assert_eq!(auto("", Source::Terminal), None);
    }

    #[test]
    fn manual_fix_guesses_the_source() {
        assert_eq!(
            fix("⏺ hello there, this is a fairly long line that wraps\n  here."),
            "hello there, this is a fairly long line that wraps here."
        );
        assert_eq!(
            fix("Clipboard history is a well-known exam-
ple of a feature that every hyphen-
ated word should survive."),
            "Clipboard history is a well-known example of a feature that every hyphenated word should survive."
        );
    }

    /// 模拟 Ink 的折行（wrap-ansi，hard: true，trim: false）：Claude Code 等终端界面就是这样排版的
    fn wrap_ansi(text: &str, cols: usize) -> Vec<String> {
        let mut rows = vec![String::new()];
        for (i, word) in text.split(' ').enumerate() {
            let mut row_len = width(rows.last().unwrap());
            if i != 0 {
                if row_len >= cols {
                    rows.push(String::new());
                    row_len = 0;
                }
                rows.last_mut().unwrap().push(' ');
                row_len += 1;
            }
            let len = width(word);
            if len > cols {
                let remaining = cols.saturating_sub(row_len);
                let this_line = 1 + (len - remaining - 1) / cols;
                let next_line = (len - 1) / cols;
                if next_line < this_line {
                    rows.push(String::new());
                }
                let mut visible = width(rows.last().unwrap());
                let n = word.chars().count();
                for (k, ch) in word.chars().enumerate() {
                    if visible + char_width(ch) <= cols {
                        rows.last_mut().unwrap().push(ch);
                    } else {
                        rows.push(ch.to_string());
                        visible = 0;
                    }
                    visible += char_width(ch);
                    if visible == cols && k < n - 1 {
                        rows.push(String::new());
                        visible = 0;
                    }
                }
                continue;
            }
            if row_len + len > cols && row_len > 0 && len > 0 {
                rows.push(String::new());
            }
            rows.last_mut().unwrap().push_str(word);
        }
        rows
    }

    /// 文档：贪心折行，中文任意两个字之间可以断开，英文在空格处断开
    fn wrap_document(text: &str, cols: usize) -> Vec<String> {
        let mut rows = vec![String::new()];
        let mut tokens: Vec<String> = Vec::new();
        for ch in text.chars() {
            match tokens.last_mut() {
                Some(t)
                    if !is_cjk(ch) && ch != ' ' && !t.ends_with(' ') && !t.chars().any(is_cjk) =>
                {
                    t.push(ch)
                }
                _ => tokens.push(ch.to_string()),
            }
        }
        for t in tokens {
            let row = rows.last_mut().unwrap();
            if t == " " {
                if !row.is_empty() {
                    row.push(' ');
                }
                continue;
            }
            if width(row) + width(&t) > cols && !row.trim().is_empty() {
                let trimmed = row.trim_end().to_string();
                *row = trimmed;
                rows.push(String::new());
            }
            rows.last_mut().unwrap().push_str(&t);
        }
        rows
    }

    const PARAGRAPHS: [&str; 5] = [
        "The watcher thread records every copy and sends a command to the UI thread, which then shows a short hint at the bottom of the screen without taking the focus away from what you are typing.",
        "队列模式打开以后，之后复制的每一条内容都会自动排到粘贴队列的末尾，直到再次关闭为止；在任何程序里按 Alt+Shift+V 就能按顺序一条一条粘出去，粘完一秒后剪贴板会恢复成原来的内容。",
        "See https://github.com/FarL1/tessel/blob/main/README.zh-CN.md#queue-mode-and-the-paste-queue-in-detail for the details, or run tessel-cli --help to list every command.",
        "运行 cargo test -p tessel-core 可以只跑核心库的测试，大约需要 5 秒；如果想看到完整的输出，加上 -- --nocapture 参数。",
        "Short one.",
    ];

    /// Claude Code 的回答在各种终端宽度下折行后，修复结果和原文一模一样
    #[test]
    fn terminal_roundtrip_at_every_width() {
        let mut tested = 0;
        'width: for cols in 24..=110 {
            let mut copied = Vec::new();
            for (i, p) in PARAGRAPHS.iter().enumerate() {
                if i > 0 {
                    copied.push(String::new());
                }
                let rows = wrap_ansi(p, cols);
                // 已知的例外：一行正好占满、下一个词又比一整行还长时，Ink 会留下一个只有空格的行，
                // 复制出来和段落之间的空行一模一样，分不出来
                if rows.iter().skip(1).any(|r| r.trim().is_empty()) {
                    continue 'width;
                }
                // 已知的例外：一个词（长链接）差不多正好一整行宽、没被切开时，
                // 和被切开的长链接分不出来，会和下一个词连在一起
                if p.split(' ').any(|t| {
                    !t.chars().any(is_cjk) && (cols.saturating_sub(10)..=cols).contains(&width(t))
                }) {
                    continue 'width;
                }
                for (k, row) in rows.into_iter().enumerate() {
                    let prefix = if i == 0 && k == 0 { "⏺ " } else { "  " };
                    copied.push(format!("{prefix}{row}"));
                }
            }
            let copied = copied.join(
                "
",
            );
            let fixed = reflow(&copied, Source::Terminal);
            assert_eq!(
                fixed.text,
                PARAGRAPHS.join(
                    "

"
                ),
                "cols={cols}
{copied}"
            );
            if cols >= 32 {
                assert_eq!(
                    auto(&copied, Source::Terminal).as_deref(),
                    Some(fixed.text.as_str()),
                    "cols={cols}"
                );
            }
            tested += 1;
        }
        // 跳过的例外宽度不能太多
        assert!(tested >= 70, "only {tested} widths tested");
    }

    /// PDF 里的一段在各种栏宽下折行后，修复结果和原文一模一样
    #[test]
    fn document_roundtrip_at_every_width() {
        for p in &PARAGRAPHS[..4] {
            for cols in 30..=110 {
                let rows = wrap_document(p, cols);
                // PDF 里不会有超出栏宽的词（模拟的折行不切开长链接）
                if rows.len() < 2 || rows.iter().any(|r| width(r) > cols) {
                    continue;
                }
                let copied = rows.join(
                    "
",
                );
                assert_eq!(
                    auto(&copied, Source::Document).as_deref(),
                    Some(*p),
                    "cols={cols}
{copied}"
                );
            }
        }
    }

    #[test]
    fn list_markers() {
        assert_eq!(list_marker("- item"), Some(2));
        assert_eq!(list_marker("12. item"), Some(4));
        assert_eq!(list_marker("3、条目"), Some(3));
        assert_eq!(list_marker("（2）条目"), Some(5));
        assert_eq!(list_marker("一、总则"), Some(4));
        assert_eq!(list_marker("2019. The"), None);
        assert_eq!(list_marker("-flag"), None);
    }
}
