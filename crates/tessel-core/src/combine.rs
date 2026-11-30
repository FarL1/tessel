//! 把粘贴队列里的几条内容合并成一次粘贴：每条一行，或者表格的一行 / 一列。
//!
//! 表格用两种格式一起写进剪贴板：
//! - 纯文本：Tab 分隔单元格、换行分隔行（记事本、代码编辑器、不认 HTML 的程序用）
//! - HTML 表格：Excel、WPS 表格、Google 表格、Word 优先读它。单元格里的换行保留在同一格里，
//!   长数字（身份证号、银行卡号）和 0 开头的编号按文本处理，不会变成科学计数法、丢掉开头的 0
//!
//! 输出的纯文本统一用 `\n` 换行，写回剪贴板时由调用方转换成 `\r\n`。

/// 合并的方式
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Layout {
    /// 每条一行（有多行的内容时，条与条之间空一行）
    Lines,
    /// 表格的一行：每条放进相邻的单元格
    Row,
    /// 表格的一列：每条占一行
    Column,
}

/// 合并的结果
#[derive(Clone, Debug, PartialEq)]
pub struct Combined {
    pub text: String,
    /// HTML 片段（只有表格才有），写入剪贴板前用 [`cf_html`] 包装
    pub html: Option<String>,
}

pub fn combine(items: &[String], layout: Layout) -> Combined {
    let items: Vec<String> = items
        .iter()
        .map(|s| s.replace("\r\n", "\n").trim_end_matches('\n').to_string())
        .collect();
    match layout {
        Layout::Lines => {
            let sep = if items.iter().any(|s| s.contains('\n')) {
                "\n\n"
            } else {
                "\n"
            };
            Combined {
                text: items.join(sep),
                html: None,
            }
        }
        Layout::Row | Layout::Column => {
            // 纯文本里单元格不能含 Tab 和换行（会被拆成别的格子），换成空格
            let flat: Vec<String> = items.iter().map(|s| s.replace(['\t', '\n'], " ")).collect();
            let cells: Vec<String> = items.iter().map(|s| html_cell(s)).collect();
            let (text, rows) = if layout == Layout::Row {
                (flat.join("\t"), format!("<tr>{}</tr>", cells.concat()))
            } else {
                (
                    flat.join("\n"),
                    cells.iter().map(|c| format!("<tr>{c}</tr>")).collect(),
                )
            };
            Combined {
                text,
                html: Some(format!("<table>{rows}</table>")),
            }
        }
    }
}

/// 一个单元格。像长数字、0 开头的编号的内容强制按文本处理（Excel 的 `mso-number-format`）
fn html_cell(s: &str) -> String {
    let body = escape(s)
        .split('\n')
        .collect::<Vec<_>>()
        // Excel 默认把 <br> 当成换到下一行；这个样式让它留在同一个单元格里
        .join("<br style=\"mso-data-placement:same-cell\">");
    if looks_like_code_number(s) {
        format!("<td style=\"mso-number-format:'\\@'\">{body}</td>")
    } else {
        format!("<td>{body}</td>")
    }
}

/// 全是数字（可以带末尾的 X，像身份证号），并且超过 11 位或以 0 开头：当成编号而不是数值
fn looks_like_code_number(s: &str) -> bool {
    let s = s.trim();
    let digits = s.strip_suffix(['X', 'x']).unwrap_or(s);
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return false;
    }
    let len = s.len();
    (len > 11) || (len > 1 && s.starts_with('0')) || digits.len() != len
}

fn escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

/// 把 HTML 片段包装成剪贴板的 "HTML Format"（CF_HTML）：带字节偏移的头 + UTF-8 的 HTML
pub fn cf_html(fragment: &str) -> Vec<u8> {
    const HEADER_LEN: usize = "Version:0.9\r\nStartHTML:0000000000\r\nEndHTML:0000000000\r\nStartFragment:0000000000\r\nEndFragment:0000000000\r\n".len();
    let prefix = "<html><head><meta charset=\"utf-8\"></head><body>\r\n<!--StartFragment-->";
    let suffix = "<!--EndFragment-->\r\n</body></html>";
    let start_html = HEADER_LEN;
    let start_fragment = start_html + prefix.len();
    let end_fragment = start_fragment + fragment.len();
    let end_html = end_fragment + suffix.len();
    let header = format!(
        "Version:0.9\r\nStartHTML:{start_html:010}\r\nEndHTML:{end_html:010}\r\nStartFragment:{start_fragment:010}\r\nEndFragment:{end_fragment:010}\r\n"
    );
    debug_assert_eq!(header.len(), HEADER_LEN);
    format!("{header}{prefix}{fragment}{suffix}").into_bytes()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn v(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn lines() {
        let c = combine(&v(&["张三", "13800001111\r\n", "北京"]), Layout::Lines);
        assert_eq!(c.text, "张三\n13800001111\n北京");
        assert_eq!(c.html, None);
        // 有多行的内容：条与条之间空一行，分得清
        let c = combine(&v(&["第一段\n第二行", "另一条"]), Layout::Lines);
        assert_eq!(c.text, "第一段\n第二行\n\n另一条");
    }

    #[test]
    fn row_and_column() {
        let c = combine(&v(&["姓名", "a\tb", "x<y\n第二行"]), Layout::Row);
        assert_eq!(c.text, "姓名\ta b\tx<y 第二行");
        let html = c.html.unwrap();
        assert!(html.starts_with("<table><tr><td>姓名</td>"), "{html}");
        assert!(html.contains("x&lt;y<br style=\"mso-data-placement:same-cell\">第二行"));
        assert_eq!(html.matches("<tr>").count(), 1);

        let c = combine(&v(&["1", "2", "3"]), Layout::Column);
        assert_eq!(c.text, "1\n2\n3");
        assert_eq!(c.html.unwrap().matches("<tr>").count(), 3);
    }

    #[test]
    fn code_numbers_stay_text() {
        assert!(looks_like_code_number("11010519491231002X"));
        assert!(looks_like_code_number("6222021234567890123"));
        assert!(looks_like_code_number("007"));
        assert!(!looks_like_code_number("42"));
        assert!(!looks_like_code_number("0"));
        assert!(!looks_like_code_number("13800001111"));
        assert!(!looks_like_code_number("3.14"));
        assert!(!looks_like_code_number("X"));
        let html = combine(&v(&["007", "42"]), Layout::Row).html.unwrap();
        assert!(html.contains("<td style=\"mso-number-format:'\\@'\">007</td><td>42</td>"));
    }

    #[test]
    fn cf_html_offsets() {
        let fragment = "<table><tr><td>中文</td></tr></table>";
        let bytes = cf_html(fragment);
        let s = String::from_utf8(bytes.clone()).unwrap();
        let field = |name: &str| -> usize {
            let at = s.find(name).unwrap() + name.len();
            s[at..at + 10].parse().unwrap()
        };
        let (sf, ef) = (field("StartFragment:"), field("EndFragment:"));
        assert_eq!(&bytes[sf..ef], fragment.as_bytes());
        assert_eq!(field("EndHTML:"), bytes.len());
        assert!(s[field("StartHTML:")..].starts_with("<html>"));
    }
}
