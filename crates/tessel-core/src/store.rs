//! SQLite 存储与搜索。
//!
//! 设计要点（来自 M0 验证，见 docs/m0-report.md #7）：
//! - `seq`（rowid）就是"最近使用"顺序。再次复制同样的内容时，删掉旧行、用新的 seq 重新插入，
//!   uuid / 创建时间 / 收藏状态保持不变。这样 FTS5 可以按 rowid 倒序遍历，凑够条数就停。
//! - FTS5 trigram 只索引前 20000 个字符，避免超长文本让索引膨胀。
//! - 搜索：≥3 个字符的词走 FTS 短语，1–2 个字符的词走 LIKE（trigram 匹配不了短词）。
//! - 图片以内容哈希命名存成 PNG 文件，数据库里只存路径和尺寸。
//! - 全文索引的内容 = 正文前 20000 字 + 备注 + 拼音索引（v3 起），由触发器维护。
//! - 同一个数据库可以被多个连接同时打开（UI 线程读、采集线程写），WAL 模式。

use std::path::{Path, PathBuf};

use rusqlite::{Connection, OptionalExtension, Row, params, params_from_iter};

use crate::classify::classify_text;
use crate::model::{Clip, Filter, ImageInfo, Kind, NewClip, Payload, RichFormats};
use crate::pinyin_index;
use crate::query::Query;
use crate::time::now_ms;

pub type Result<T> = rusqlite::Result<T>;

/// 单条文本最多保存的字符数（再长的内容会被截断）
pub(crate) const MAX_TEXT_CHARS: usize = 1_000_000;
/// 写入多少条之后做一次清理
const PRUNE_EVERY: u32 = 50;
/// 默认最多保留的未收藏记录数
pub const DEFAULT_KEEP: usize = 5_000;

const SCHEMA_VERSION: i32 = 6;

/// v3 → v4：片段
const MIGRATE_V4: &str = "ALTER TABLE clips ADD COLUMN snippet INTEGER NOT NULL DEFAULT 0;";

/// v4 → v5：图片里识别出的文字（NULL = 还没识别，'' = 识别过但没有文字）
const MIGRATE_V5: &str = "ALTER TABLE clips ADD COLUMN ocr TEXT;";

/// v5 → v6：本机片段热键槽位，不写入片段本身。
const MIGRATE_V6: &str = "
CREATE TABLE IF NOT EXISTS snippet_slots (
    slot INTEGER PRIMARY KEY CHECK (slot BETWEEN 0 AND 8),
    uuid TEXT NOT NULL UNIQUE REFERENCES clips(uuid) ON DELETE CASCADE
);
CREATE TRIGGER IF NOT EXISTS clips_snippet_slot_au AFTER UPDATE OF snippet ON clips
WHEN new.snippet = 0 BEGIN
    DELETE FROM snippet_slots WHERE uuid = new.uuid;
END;
";

/// v1 → v2：文本的富格式
const MIGRATE_V2: &str =
    "ALTER TABLE clips ADD COLUMN html BLOB; ALTER TABLE clips ADD COLUMN rtf BLOB;";

const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS clips (
    seq          INTEGER PRIMARY KEY,
    uuid         TEXT NOT NULL UNIQUE,
    kind         TEXT NOT NULL,
    content      TEXT NOT NULL,
    hash         TEXT NOT NULL UNIQUE,
    source       TEXT,
    created_at   INTEGER NOT NULL,
    last_used_at INTEGER NOT NULL,
    use_count    INTEGER NOT NULL DEFAULT 1,
    pinned       INTEGER NOT NULL DEFAULT 0,
    lang         TEXT,
    img_file     TEXT,
    img_w        INTEGER,
    img_h        INTEGER,
    img_bytes    INTEGER
);
CREATE INDEX IF NOT EXISTS idx_clips_kind ON clips(kind, seq DESC);
CREATE INDEX IF NOT EXISTS idx_clips_pinned ON clips(pinned, seq DESC);
CREATE VIRTUAL TABLE IF NOT EXISTS clip_fts USING fts5(
    content, content='clips', content_rowid='seq', tokenize='trigram'
);
CREATE TRIGGER IF NOT EXISTS clips_ai AFTER INSERT ON clips BEGIN
    INSERT INTO clip_fts(rowid, content) VALUES (new.seq, substr(new.content, 1, 20000));
END;
CREATE TRIGGER IF NOT EXISTS clips_ad AFTER DELETE ON clips BEGIN
    INSERT INTO clip_fts(clip_fts, rowid, content)
    VALUES ('delete', old.seq, substr(old.content, 1, 20000));
END;
";

/// 去重用的内容哈希：文本类按"类型 + 内容"，图片按 PNG 字节
pub(crate) fn text_hash(kind: Kind, content: &str) -> String {
    let mut h = blake3::Hasher::new();
    h.update(kind.as_str().as_bytes());
    h.update(&[0]);
    h.update(content.as_bytes());
    h.finalize().to_hex().to_string()
}

pub(crate) fn image_hash(png: &[u8]) -> String {
    blake3::hash(png).to_hex().to_string()
}

/// 全文索引里一条记录的文本。`row` 是触发器里的 `new.` / `old.`，迁移时为空。
/// 插入和删除必须用完全相同的表达式，否则外部内容表的索引会损坏。
fn fts_text(row: &str) -> String {
    format!(
        "substr({row}content, 1, 20000) || char(10) || coalesce({row}note, '') \
         || char(10) || coalesce({row}py, '') || char(10) || coalesce({row}ocr, '')"
    )
}

/// 触发器：正文、备注、拼音、识别出的文字任何一个变了都同步全文索引
fn fts_triggers() -> String {
    let (new, old) = (fts_text("new."), fts_text("old."));
    format!(
        "CREATE TRIGGER clips_ai AFTER INSERT ON clips BEGIN
             INSERT INTO clip_fts(rowid, content) VALUES (new.seq, {new});
         END;
         CREATE TRIGGER clips_ad AFTER DELETE ON clips BEGIN
             INSERT INTO clip_fts(clip_fts, rowid, content) VALUES ('delete', old.seq, {old});
         END;
         CREATE TRIGGER clips_au AFTER UPDATE OF content, note, py, ocr ON clips BEGIN
             INSERT INTO clip_fts(clip_fts, rowid, content) VALUES ('delete', old.seq, {old});
             INSERT INTO clip_fts(rowid, content) VALUES (new.seq, {new});
         END;"
    )
}

/// v2 → v3：备注、拼音索引（全文索引在所有迁移之后统一重建）
fn migrate_v3(tx: &rusqlite::Transaction) -> Result<()> {
    tx.execute_batch(
        "DROP TRIGGER IF EXISTS clips_ai;
         DROP TRIGGER IF EXISTS clips_ad;
         DROP TRIGGER IF EXISTS clips_au;
         ALTER TABLE clips ADD COLUMN note TEXT;
         ALTER TABLE clips ADD COLUMN py TEXT;",
    )?;
    let rows: Vec<(i64, String)> = tx
        .prepare("SELECT seq, substr(content, 1, 2000) FROM clips WHERE kind != 'image'")?
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<Result<_>>()?;
    {
        let mut update = tx.prepare("UPDATE clips SET py = ?1 WHERE seq = ?2")?;
        for (seq, text) in rows {
            if let Some(py) = pinyin_index::index_text(&text) {
                update.execute(params![py, seq])?;
            }
        }
    }
    Ok(())
}

/// 按当前的表达式重建全文索引和触发器（索引内容的组成变化之后调用）
fn rebuild_fts(tx: &rusqlite::Transaction) -> Result<()> {
    tx.execute_batch(&format!(
        "DROP TRIGGER IF EXISTS clips_ai;
         DROP TRIGGER IF EXISTS clips_ad;
         DROP TRIGGER IF EXISTS clips_au;
         INSERT INTO clip_fts(clip_fts) VALUES ('delete-all');
         INSERT INTO clip_fts(rowid, content) SELECT seq, {} FROM clips;
         {}",
        fts_text(""),
        fts_triggers()
    ))
}

/// 列表查询只取内容的前 N 个字符（标题、文件数、颜色都够用），完整内容用 `get()` 按需读取
pub const LIST_CONTENT_CHARS: usize = 4000;

const LIST_COLUMNS: &str = "c.seq, c.uuid, c.kind, substr(c.content, 1, 4000), c.source,      c.created_at, c.last_used_at, c.use_count, c.pinned, c.lang, c.img_file, c.img_w, c.img_h, c.img_bytes, \n     (c.html IS NOT NULL OR c.rtf IS NOT NULL), c.note, c.snippet, substr(c.ocr, 1, 300)";

const COLUMNS: &str = "c.seq, c.uuid, c.kind, c.content, c.source, c.created_at, c.last_used_at, \
     c.use_count, c.pinned, c.lang, c.img_file, c.img_w, c.img_h, c.img_bytes,      (c.html IS NOT NULL OR c.rtf IS NOT NULL), c.note, c.snippet, c.ocr";

/// 各分类的条数（用于分类标签上的数字）
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Counts {
    pub total: usize,
    pub pinned: usize,
    pub snippets: usize,
    pub by_kind: [usize; 6],
}

impl Counts {
    pub fn get(&self, filter: Filter) -> usize {
        match filter {
            Filter::All => self.total,
            Filter::Pinned => self.pinned,
            Filter::Snippets => self.snippets,
            Filter::Kind(k) => self.by_kind[Kind::ALL.iter().position(|x| *x == k).unwrap_or(0)],
        }
    }
}

pub struct Store {
    pub(crate) conn: Connection,
    pub(crate) images_dir: PathBuf,
    inserts_since_prune: u32,
    keep: usize,
}

impl Store {
    /// 打开（或创建）`dir/tessel.db`，图片存放在 `dir/images/`
    pub fn open(dir: &Path) -> Result<Self> {
        let images_dir = dir.join("images");
        let _ = std::fs::create_dir_all(&images_dir);
        let mut conn = Connection::open(dir.join("tessel.db"))?;
        conn.execute_batch(
            "PRAGMA journal_mode = WAL;
             PRAGMA synchronous = NORMAL;
             PRAGMA busy_timeout = 3000;
             PRAGMA foreign_keys = ON;",
        )?;
        let version: i32 = conn.query_row("PRAGMA user_version", [], |r| r.get(0))?;
        if version < SCHEMA_VERSION {
            // 逐级迁移，放在一个事务里：中途失败不会留下半升级的数据库
            let tx = conn.transaction()?;
            if version < 1 {
                tx.execute_batch(SCHEMA)?;
            }
            if version < 2 {
                tx.execute_batch(MIGRATE_V2)?;
            }
            if version < 3 {
                migrate_v3(&tx)?;
            }
            if version < 4 {
                tx.execute_batch(MIGRATE_V4)?;
            }
            if version < 5 {
                tx.execute_batch(MIGRATE_V5)?;
                // 索引内容加了识别出的文字（v3 加了备注和拼音），统一重建一次
                rebuild_fts(&tx)?;
            }
            if version < 6 {
                tx.execute_batch(MIGRATE_V6)?;
            }
            tx.execute_batch(&format!("PRAGMA user_version = {SCHEMA_VERSION};"))?;
            tx.commit()?;
        }
        Ok(Self {
            conn,
            images_dir,
            inserts_since_prune: 0,
            keep: DEFAULT_KEEP,
        })
    }

    pub fn set_keep(&mut self, keep: usize) {
        self.keep = keep;
    }

    /// 内容和最近的一条记录相同时返回它的 uuid（启动时读取剪贴板：内容没变就不用再记一次，
    /// 否则每次启动都会给它的使用次数加一）
    pub fn latest_if_same(&self, payload: &Payload) -> Result<Option<String>> {
        let hash = match payload {
            Payload::Text(text) => {
                let text: String = text.chars().take(MAX_TEXT_CHARS).collect();
                text_hash(classify_text(&text).0, &text)
            }
            Payload::Files(files) => text_hash(Kind::File, &files.join("\n")),
            Payload::Image { png, .. } => image_hash(png),
        };
        let latest: Option<(String, String)> = self
            .conn
            .query_row(
                "SELECT hash, uuid FROM clips ORDER BY seq DESC LIMIT 1",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        Ok(latest.and_then(|(h, uuid)| (h == hash).then_some(uuid)))
    }

    /// 位置编号（[`record`](Self::record) 的返回值）对应的记录 uuid；之后又被使用、删除过时返回 `None`
    pub fn uuid_at(&self, seq: i64) -> Result<Option<String>> {
        self.conn
            .query_row("SELECT uuid FROM clips WHERE seq = ?1", [seq], |r| r.get(0))
            .optional()
    }

    /// 记录一条新采集的内容。内容相同（哈希相同）时不新增，而是把已有记录提到最前。
    /// 返回记录的 seq；空内容返回 `None`。
    pub fn record(&mut self, new: NewClip) -> Result<Option<i64>> {
        let now = now_ms();
        let rich = new.rich;
        let (kind, content, lang, image) = match new.payload {
            Payload::Text(text) => {
                if text.trim().is_empty() {
                    return Ok(None);
                }
                let text = if text.chars().count() > MAX_TEXT_CHARS {
                    text.chars().take(MAX_TEXT_CHARS).collect()
                } else {
                    text
                };
                let (kind, lang) = classify_text(&text);
                (kind, text, lang, None)
            }
            Payload::Files(files) => {
                if files.is_empty() {
                    return Ok(None);
                }
                (Kind::File, files.join("\n"), None, None)
            }
            Payload::Image { png, width, height } => (
                Kind::Image,
                format!("图片 {width}×{height}"),
                None,
                Some((png, width, height)),
            ),
        };

        let hash = match &image {
            Some((png, ..)) => image_hash(png),
            None => text_hash(kind, &content),
        };

        // 文件路径里的中文也能用拼音搜到
        let py = match image {
            Some(_) => None,
            None => pinyin_index::index_text(&content),
        };

        let tx = self.conn.transaction()?;
        let existing = tx
            .query_row(
                "SELECT uuid, created_at, use_count, pinned, source, img_file, img_w, img_h, img_bytes,
                        html, rtf, note, snippet, ocr
                 FROM clips WHERE hash = ?1",
                [&hash],
                |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, i64>(1)?,
                        r.get::<_, i64>(2)?,
                        r.get::<_, bool>(3)?,
                        r.get::<_, Option<String>>(4)?,
                        r.get::<_, Option<String>>(5)?,
                        r.get::<_, Option<i64>>(6)?,
                        r.get::<_, Option<i64>>(7)?,
                        r.get::<_, Option<i64>>(8)?,
                        RichFormats {
                            html: r.get(9)?,
                            rtf: r.get(10)?,
                        },
                        r.get::<_, Option<String>>(11)?,
                        r.get::<_, bool>(12)?,
                        r.get::<_, Option<String>>(13)?,
                    ))
                },
            )
            .optional()?;

        let is_new = existing.is_none();
        // 备注、片段标记跟着内容走：再次复制同样的内容不会丢
        let note = existing.as_ref().and_then(|e| e.10.clone());
        let snippet = existing.as_ref().is_some_and(|e| e.11);
        // 同一张图片再次复制：已经识别出的文字留着，不用重新识别
        let ocr = existing.as_ref().and_then(|e| e.12.clone());
        // 重录会先删后插，外键会释放槽位；同一 UUID 的槽位在事务内恢复。
        let slot: Option<i64> = if let Some(clip) = existing.as_ref().filter(|_| snippet) {
            tx.query_row(
                "SELECT slot FROM snippet_slots WHERE uuid = ?1",
                [&clip.0],
                |r| r.get(0),
            )
            .optional()?
        } else {
            None
        };
        let (uuid, created_at, use_count, pinned, source, img_file, img_w, img_h, img_bytes, rich) =
            match existing {
                Some((
                    uuid,
                    created,
                    count,
                    pinned,
                    old_source,
                    file,
                    w,
                    h,
                    bytes,
                    old_rich,
                    _,
                    _,
                    _,
                )) => {
                    tx.execute("DELETE FROM clips WHERE hash = ?1", [&hash])?;
                    let source = if new.from_self {
                        old_source
                    } else {
                        new.source.or(old_source)
                    };
                    // 这次没带富格式（比如"粘贴为纯文本"后被重新采集）时，保留之前的
                    let rich = if rich.is_empty() { old_rich } else { rich };
                    (
                        uuid,
                        created,
                        count + 1,
                        pinned,
                        source,
                        file,
                        w,
                        h,
                        bytes,
                        rich,
                    )
                }
                None => {
                    let (file, w, h, bytes) = match &image {
                        Some((png, w, h)) => {
                            let name = format!("{hash}.png");
                            let path = self.images_dir.join(&name);
                            if !path.exists() {
                                std::fs::write(&path, png).map_err(|e| {
                                    rusqlite::Error::ToSqlConversionFailure(Box::new(e))
                                })?;
                            }
                            (
                                Some(name),
                                Some(*w as i64),
                                Some(*h as i64),
                                Some(png.len() as i64),
                            )
                        }
                        None => (None, None, None, None),
                    };
                    (
                        uuid::Uuid::now_v7().to_string(),
                        now,
                        1,
                        false,
                        if new.from_self { None } else { new.source },
                        file,
                        w,
                        h,
                        bytes,
                        rich,
                    )
                }
            };
        // 只有文本类才保存富格式
        let rich = if image.is_none() && kind != Kind::File {
            rich
        } else {
            RichFormats::default()
        };

        tx.execute(
            "INSERT INTO clips (uuid, kind, content, hash, source, created_at, last_used_at,
                                use_count, pinned, lang, img_file, img_w, img_h, img_bytes,
                                html, rtf, note, py, snippet, ocr)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18,
                     ?19, ?20)",
            params![
                uuid,
                kind.as_str(),
                content,
                hash,
                source,
                created_at,
                now,
                use_count,
                pinned,
                lang,
                img_file,
                img_w,
                img_h,
                img_bytes,
                rich.html,
                rich.rtf,
                note,
                py,
                snippet,
                ocr
            ],
        )?;
        let seq = tx.last_insert_rowid();
        if let Some(slot) = slot {
            tx.execute(
                "INSERT INTO snippet_slots (slot, uuid) VALUES (?1, ?2)",
                params![slot, uuid],
            )?;
        }
        tx.commit()?;

        if is_new {
            self.inserts_since_prune += 1;
            if self.inserts_since_prune >= PRUNE_EVERY {
                self.inserts_since_prune = 0;
                self.prune(self.keep)?;
            }
        }
        Ok(Some(seq))
    }

    /// 修改一条文本记录的内容（重新识别类型）。位置、收藏状态、uuid 保持不变；
    /// 原来的 HTML / RTF 格式和新文本对不上了，一并丢弃。
    /// 改完后和另一条记录内容相同时，合并成这一条（收藏状态取两者之一）。
    /// 返回新的类型；记录不存在、是图片 / 文件、或新内容为空时返回 `None`。
    pub fn update_text(&mut self, uuid: &str, text: &str) -> Result<Option<Kind>> {
        if text.trim().is_empty() {
            return Ok(None);
        }
        let text: String = text.chars().take(MAX_TEXT_CHARS).collect();
        let (kind, lang) = classify_text(&text);
        let hash = text_hash(kind, &text);

        let tx = self.conn.transaction()?;
        let current: Option<(i64, String)> = tx
            .query_row("SELECT seq, kind FROM clips WHERE uuid = ?1", [uuid], |r| {
                Ok((r.get(0)?, r.get(1)?))
            })
            .optional()?;
        let Some((seq, old_kind)) = current else {
            return Ok(None);
        };
        if matches!(Kind::parse(&old_kind), Kind::Image | Kind::File) {
            return Ok(None);
        }
        // 和另一条记录撞了：删掉那条，继承它的收藏状态
        let merged_pin: bool = tx
            .query_row(
                "DELETE FROM clips WHERE hash = ?1 AND uuid != ?2 RETURNING pinned",
                params![hash, uuid],
                |r| r.get(0),
            )
            .optional()?
            .unwrap_or(false);
        // 全文索引由 clips_au 触发器同步
        tx.execute(
            "UPDATE clips SET kind = ?1, content = ?2, hash = ?3, lang = ?4, html = NULL, rtf = NULL,
                              pinned = pinned OR ?5, py = ?6
             WHERE seq = ?7",
            params![
                kind.as_str(),
                text,
                hash,
                lang,
                merged_pin,
                pinyin_index::index_text(&text),
                seq
            ],
        )?;
        tx.commit()?;
        Ok(Some(kind))
    }

    /// 保存图片里识别出的文字（没有文字时传空字符串，表示已经识别过）
    pub fn set_ocr(&self, uuid: &str, text: &str) -> Result<()> {
        // 图片的正文只是"图片 W×H"，拼音索引用识别出的文字来建，中文截图也能用拼音搜
        self.conn.execute(
            "UPDATE clips SET ocr = ?1, py = ?2 WHERE uuid = ?3",
            params![text, pinyin_index::index_text(text), uuid],
        )?;
        Ok(())
    }

    /// 还没识别过文字的图片（新的在前）：uuid 和图片文件
    pub fn images_pending_ocr(&self, limit: usize) -> Result<Vec<(String, PathBuf)>> {
        let mut stmt = self.conn.prepare(
            "SELECT uuid, img_file FROM clips
             WHERE kind = 'image' AND ocr IS NULL AND img_file IS NOT NULL
             ORDER BY seq DESC LIMIT ?1",
        )?;
        let rows = stmt.query_map([limit as i64], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
        })?;
        rows.map(|r| r.map(|(uuid, file)| (uuid, self.images_dir.join(file))))
            .collect()
    }

    /// 标记 / 取消片段
    pub fn set_snippet(&self, uuid: &str, snippet: bool) -> Result<()> {
        self.conn.execute(
            "UPDATE clips SET snippet = ?1 WHERE uuid = ?2",
            params![snippet, uuid],
        )?;
        Ok(())
    }

    /// 读取本机的 9 个片段热键槽位，按 0-based 槽位编号返回 UUID。
    pub fn snippet_slots(&self) -> Result<[Option<String>; 9]> {
        let mut slots: [Option<String>; 9] = Default::default();
        let mut stmt = self.conn.prepare("SELECT slot, uuid FROM snippet_slots")?;
        let mut rows = stmt.query([])?;
        while let Some(row) = rows.next()? {
            let slot: i64 = row.get(0)?;
            slots[slot as usize] = Some(row.get(1)?);
        }
        Ok(slots)
    }

    /// 为已有片段绑定 0-based 槽位（`None` 解绑）；不能覆盖其他片段。
    pub fn set_snippet_slot(&mut self, uuid: &str, slot: Option<usize>) -> Result<()> {
        let tx = self
            .conn
            .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        tx.query_row(
            "SELECT 1 FROM clips WHERE uuid = ?1 AND snippet <> 0",
            [uuid],
            |_| Ok(()),
        )?;
        if let Some(slot) = slot {
            let slot = i64::try_from(slot)
                .map_err(|e| rusqlite::Error::ToSqlConversionFailure(Box::new(e)))?;
            tx.execute(
                "INSERT INTO snippet_slots (slot, uuid) VALUES (?1, ?2)
                 ON CONFLICT(uuid) DO UPDATE SET slot = excluded.slot",
                params![slot, uuid],
            )?;
        } else {
            tx.execute("DELETE FROM snippet_slots WHERE uuid = ?1", [uuid])?;
        }
        tx.commit()
    }

    /// 新建一条片段，返回它的 uuid；内容为空时返回 `None`。
    /// 和已有记录内容相同时，把那条标记为片段。
    pub fn create_snippet(&mut self, text: &str) -> Result<Option<String>> {
        let Some(seq) = self.record(NewClip {
            payload: Payload::Text(text.to_string()),
            source: None,
            from_self: true,
            rich: RichFormats::default(),
        })?
        else {
            return Ok(None);
        };
        let uuid: String =
            self.conn
                .query_row("SELECT uuid FROM clips WHERE seq = ?1", [seq], |r| r.get(0))?;
        self.set_snippet(&uuid, true)?;
        Ok(Some(uuid))
    }

    /// 设置备注（可以带 `#标签`）；空白表示删除备注
    pub fn set_note(&self, uuid: &str, note: &str) -> Result<()> {
        let note = note.trim().replace('＃', "#");
        let note = (!note.is_empty()).then_some(note);
        self.conn.execute(
            "UPDATE clips SET note = ?1 WHERE uuid = ?2",
            params![note, uuid],
        )?;
        Ok(())
    }

    /// 读取一条记录的完整内容
    pub fn get(&self, uuid: &str) -> Result<Option<Clip>> {
        self.conn
            .query_row(
                &format!("SELECT {COLUMNS} FROM clips c WHERE c.uuid = ?1"),
                [uuid],
                |r| self.row_to_clip(r),
            )
            .optional()
    }

    /// 模板 `{clipboard}` 使用的最近一条普通文本，排除指定记录和所有片段。
    pub fn latest_template_text(&self, exclude_uuid: &str) -> Result<Option<String>> {
        self.conn
            .query_row(
                "SELECT content FROM clips WHERE uuid <> ?1 AND snippet = 0 AND kind NOT IN (?2, ?3)
                 ORDER BY seq DESC LIMIT 1",
                params![exclude_uuid, Kind::Image.as_str(), Kind::File.as_str()],
                |r| r.get(0),
            )
            .optional()
    }

    /// 读取一条记录的富格式（列表和预览不需要，粘贴时才读）
    pub fn rich_formats(&self, uuid: &str) -> Result<RichFormats> {
        self.conn
            .query_row("SELECT html, rtf FROM clips WHERE uuid = ?1", [uuid], |r| {
                Ok(RichFormats {
                    html: r.get(0)?,
                    rtf: r.get(1)?,
                })
            })
            .optional()
            .map(Option::unwrap_or_default)
    }

    /// 清空所有未收藏的记录，返回删除的条数
    pub fn clear_unpinned(&mut self) -> Result<usize> {
        self.prune(0)
    }

    /// 搜索。空格分隔多个关键词（AND）；结果按最近使用倒序。
    /// 返回的 `content` 最多 `LIST_CONTENT_CHARS` 个字符。
    /// `query` 支持前缀过滤语法（`app:` `type:` `is:` `-词`），见 [`Query`]
    pub fn search(&self, query: &str, filter: Filter, limit: usize) -> Result<Vec<Clip>> {
        let q = Query::parse(query);
        let (long, short): (Vec<&str>, Vec<&str>) = q
            .terms
            .iter()
            .map(String::as_str)
            .partition(|t| t.chars().count() >= 3);
        let like = |s: &str| {
            format!(
                "%{}%",
                s.replace('\\', "\\\\")
                    .replace('%', "\\%")
                    .replace('_', "\\_")
            )
        };

        let mut conds: Vec<String> = Vec::new();
        let mut args: Vec<String> = Vec::new();
        match filter {
            Filter::All => {}
            Filter::Kind(k) => {
                conds.push("c.kind = ?".into());
                args.push(k.as_str().into());
            }
            Filter::Pinned => conds.push("c.pinned = 1".into()),
            Filter::Snippets => conds.push("c.snippet = 1".into()),
        }
        if q.snippet {
            conds.push("c.snippet = 1".into());
        }
        if let Some(k) = q.kind {
            conds.push("c.kind = ?".into());
            args.push(k.as_str().into());
        }
        if q.pinned {
            conds.push("c.pinned = 1".into());
        }
        if q.rich {
            conds.push("(c.html IS NOT NULL OR c.rtf IS NOT NULL)".into());
        }
        for t in &q.tags {
            conds.push("c.note LIKE ? ESCAPE '\\'".into());
            args.push(like(&format!("#{t}")));
        }
        for s in &q.sources {
            conds.push("c.source LIKE ? ESCAPE '\\'".into());
            args.push(like(s));
        }
        // 短词：正文、备注，像拼音的再加上拼音首字母
        // （不比对全拼：两个字母在全拼里到处都有，比如 hi 在 shi、zhi 里）
        for s in &short {
            let pattern = like(s);
            if pinyin_index::is_pinyin_query(s) {
                conds.push(
                    "(c.content LIKE ? ESCAPE '\\' OR c.note LIKE ? ESCAPE '\\' \
                     OR c.ocr LIKE ? ESCAPE '\\' \
                     OR substr(c.py, 1, instr(c.py, ' ') - 1) LIKE ? ESCAPE '\\')"
                        .into(),
                );
                args.extend([pattern.clone(), pattern.clone(), pattern.clone(), pattern]);
            } else {
                conds.push(
                    "(c.content LIKE ? ESCAPE '\\' OR c.note LIKE ? ESCAPE '\\' \
                     OR c.ocr LIKE ? ESCAPE '\\')"
                        .into(),
                );
                args.extend([pattern.clone(), pattern.clone(), pattern]);
            }
        }
        for s in &q.excluded {
            conds.push(
                "c.content NOT LIKE ? ESCAPE '\\' AND coalesce(c.note, '') NOT LIKE ? ESCAPE '\\'"
                    .into(),
            );
            let pattern = like(s);
            args.extend([pattern.clone(), pattern]);
        }
        let where_extra: String = conds.iter().map(|c| format!(" AND {c}")).collect();

        let sql = if long.is_empty() {
            format!(
                "SELECT {LIST_COLUMNS} FROM clips c WHERE 1=1{where_extra} ORDER BY c.seq DESC LIMIT {limit}"
            )
        } else {
            let fts = long
                .iter()
                .map(|t| format!("\"{}\"", t.replace('"', "\"\"")))
                .collect::<Vec<_>>()
                .join(" ");
            args.insert(0, fts);
            format!(
                "SELECT {LIST_COLUMNS} FROM clip_fts JOIN clips c ON c.seq = clip_fts.rowid
                 WHERE clip_fts MATCH ?{where_extra} ORDER BY clip_fts.rowid DESC LIMIT {limit}"
            )
        };

        let mut stmt = self.conn.prepare_cached(&sql)?;
        let rows = stmt.query_map(params_from_iter(args.iter()), |r| self.row_to_clip(r))?;
        rows.collect()
    }

    pub fn counts(&self) -> Result<Counts> {
        let mut counts = Counts::default();
        let mut stmt = self
            .conn
            .prepare_cached("SELECT kind, count(*) FROM clips GROUP BY kind")?;
        let rows = stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)))?;
        for row in rows {
            let (kind, n) = row?;
            let kind = Kind::parse(&kind);
            let ix = Kind::ALL.iter().position(|k| *k == kind).unwrap_or(0);
            counts.by_kind[ix] += n as usize;
            counts.total += n as usize;
        }
        (counts.pinned, counts.snippets) = self.conn.query_row(
            "SELECT coalesce(sum(pinned), 0), coalesce(sum(snippet), 0) FROM clips",
            [],
            |r| Ok((r.get::<_, i64>(0)? as usize, r.get::<_, i64>(1)? as usize)),
        )?;
        Ok(counts)
    }

    pub fn set_pinned(&self, uuid: &str, pinned: bool) -> Result<()> {
        self.conn.execute(
            "UPDATE clips SET pinned = ?1 WHERE uuid = ?2",
            params![pinned, uuid],
        )?;
        Ok(())
    }

    pub fn delete(&self, uuid: &str) -> Result<()> {
        let file: Option<Option<String>> = self
            .conn
            .query_row("SELECT img_file FROM clips WHERE uuid = ?1", [uuid], |r| {
                r.get(0)
            })
            .optional()?;
        self.conn
            .execute("DELETE FROM clips WHERE uuid = ?1", [uuid])?;
        if let Some(Some(name)) = file {
            let _ = std::fs::remove_file(self.images_dir.join(name));
        }
        Ok(())
    }

    /// 只保留最近的 `keep` 条普通记录（收藏的、片段永远保留）
    pub fn prune(&mut self, keep: usize) -> Result<usize> {
        let mut stmt = self.conn.prepare(
            "DELETE FROM clips WHERE pinned = 0 AND snippet = 0 AND seq NOT IN
               (SELECT seq FROM clips WHERE pinned = 0 AND snippet = 0 ORDER BY seq DESC LIMIT ?1)
             RETURNING img_file",
        )?;
        let files: Vec<Option<String>> = stmt
            .query_map([keep as i64], |r| r.get(0))?
            .collect::<Result<_>>()?;
        for name in files.iter().flatten() {
            let _ = std::fs::remove_file(self.images_dir.join(name));
        }
        Ok(files.len())
    }

    fn row_to_clip(&self, r: &Row) -> Result<Clip> {
        let img_file: Option<String> = r.get(10)?;
        let image = match img_file {
            Some(name) => Some(ImageInfo {
                path: self.images_dir.join(name),
                width: r.get::<_, Option<i64>>(11)?.unwrap_or(0) as u32,
                height: r.get::<_, Option<i64>>(12)?.unwrap_or(0) as u32,
                bytes: r.get::<_, Option<i64>>(13)?.unwrap_or(0) as u64,
            }),
            None => None,
        };
        Ok(Clip {
            seq: r.get(0)?,
            uuid: r.get(1)?,
            kind: Kind::parse(&r.get::<_, String>(2)?),
            content: r.get(3)?,
            source: r.get(4)?,
            created_at: r.get(5)?,
            last_used_at: r.get(6)?,
            use_count: r.get(7)?,
            pinned: r.get(8)?,
            lang: r.get(9)?,
            image,
            has_rich: r.get(14)?,
            note: r.get(15)?,
            snippet: r.get(16)?,
            ocr: r.get::<_, Option<String>>(17)?.filter(|t| !t.is_empty()),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 测试用的临时目录，离开作用域时删除
    struct TempDir(std::path::PathBuf);

    impl TempDir {
        fn new(name: &str) -> Self {
            let dir = std::env::temp_dir().join(format!(
                "tessel-test-{name}-{}-{}",
                std::process::id(),
                now_ms()
            ));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            Self(dir)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    /// 临时目录里的存储。先关闭数据库再删目录（Windows 上打开的文件删不掉）
    struct TempStore {
        store: Option<Store>,
        _dir: TempDir,
    }

    impl std::ops::Deref for TempStore {
        type Target = Store;
        fn deref(&self) -> &Store {
            self.store.as_ref().unwrap()
        }
    }

    impl std::ops::DerefMut for TempStore {
        fn deref_mut(&mut self) -> &mut Store {
            self.store.as_mut().unwrap()
        }
    }

    impl Drop for TempStore {
        fn drop(&mut self) {
            self.store.take();
        }
    }

    fn temp_store(name: &str) -> TempStore {
        let dir = TempDir::new(name);
        TempStore {
            store: Some(Store::open(&dir.0).unwrap()),
            _dir: dir,
        }
    }

    fn text(s: &str, source: &str) -> NewClip {
        NewClip {
            payload: Payload::Text(s.into()),
            source: Some(source.into()),
            from_self: false,
            rich: Default::default(),
        }
    }

    #[test]
    fn record_dedup_and_bump() {
        let mut store = temp_store("dedup");
        let a = store.record(text("第一条内容", "记事本")).unwrap().unwrap();
        let b = store.record(text("第二条内容", "微信")).unwrap().unwrap();
        assert!(b > a);
        // 再次复制第一条：不新增，提到最前，使用次数 +1，来源更新
        let a2 = store.record(text("第一条内容", "Chrome")).unwrap().unwrap();
        assert!(a2 > b);
        let all = store.search("", Filter::All, 10).unwrap();
        assert_eq!(all.len(), 2);
        assert_eq!(all[0].content, "第一条内容");
        assert_eq!(all[0].use_count, 2);
        assert_eq!(all[0].source.as_deref(), Some("Chrome"));
        // Tessel 自己写入的不改来源
        store
            .record(NewClip {
                payload: Payload::Text("第二条内容".into()),
                source: Some("Tessel".into()),
                from_self: true,
                rich: Default::default(),
            })
            .unwrap();
        let all = store.search("", Filter::All, 10).unwrap();
        assert_eq!(all[0].content, "第二条内容");
        assert_eq!(all[0].source.as_deref(), Some("微信"));
        // 空白内容不记录
        assert_eq!(store.record(text("   \n ", "x")).unwrap(), None);
    }

    #[test]
    fn latest_if_same_and_uuid_at() {
        let mut store = temp_store("latest");
        let text_payload = |s: &str| Payload::Text(s.into());
        assert_eq!(store.latest_if_same(&text_payload("第一条")).unwrap(), None);
        let a = store.record(text("第一条", "记事本")).unwrap().unwrap();
        let uuid = store.uuid_at(a).unwrap().unwrap();
        assert_eq!(
            store.latest_if_same(&text_payload("第一条")).unwrap(),
            Some(uuid.clone())
        );
        store.record(text("https://example.com", "Chrome")).unwrap();
        assert_eq!(store.latest_if_same(&text_payload("第一条")).unwrap(), None);
        // 链接类型也按同样的方式算哈希
        let link = text_payload("https://example.com");
        assert!(store.latest_if_same(&link).unwrap().is_some());
        // 再次使用后位置变了，旧位置找不到；uuid 不变
        let a2 = store.record(text("第一条", "记事本")).unwrap().unwrap();
        assert_eq!(store.uuid_at(a).unwrap(), None);
        assert_eq!(store.uuid_at(a2).unwrap(), Some(uuid));
        let files = Payload::Files(vec!["C:/a.txt".into(), "C:/b.txt".into()]);
        store
            .record(NewClip {
                payload: files.clone(),
                source: None,
                from_self: false,
                rich: Default::default(),
            })
            .unwrap();
        assert!(store.latest_if_same(&files).unwrap().is_some());
    }

    #[test]
    fn search_long_short_and_filters() {
        let mut store = temp_store("search");
        store
            .record(text("剪贴板历史记录支持全文搜索", "a"))
            .unwrap();
        store.record(text("多设备同步：局域网直连", "b")).unwrap();
        store
            .record(text("https://github.com/tessel", "c"))
            .unwrap();
        store.record(text("#4F6BED", "d")).unwrap();

        // ≥3 字符：FTS
        assert_eq!(store.search("剪贴板", Filter::All, 10).unwrap().len(), 1);
        // 2 字符：LIKE（trigram 匹配不了）
        assert_eq!(store.search("同步", Filter::All, 10).unwrap().len(), 1);
        // 长短混合
        assert_eq!(
            store.search("局域网 同步", Filter::All, 10).unwrap().len(),
            1
        );
        // 大小写不敏感
        assert_eq!(store.search("GITHUB", Filter::All, 10).unwrap().len(), 1);
        // 分类筛选
        assert_eq!(
            store
                .search("", Filter::Kind(Kind::Link), 10)
                .unwrap()
                .len(),
            1
        );
        assert_eq!(
            store
                .search("", Filter::Kind(Kind::Color), 10)
                .unwrap()
                .len(),
            1
        );
        // LIKE 通配符要转义
        assert_eq!(store.search("%", Filter::All, 10).unwrap().len(), 0);

        let counts = store.counts().unwrap();
        assert_eq!(counts.total, 4);
        assert_eq!(counts.get(Filter::Kind(Kind::Text)), 2);
    }

    #[test]
    fn search_prefix_filters() {
        let mut store = temp_store("prefix");
        store.record(text("报销单 3 月", "飞书")).unwrap();
        store.record(text("报销草稿", "飞书")).unwrap();
        store.record(text("报销流程说明", "微信")).unwrap();
        store
            .record(text("https://example.com/报销", "Google Chrome"))
            .unwrap();
        let hits = |q: &str| -> Vec<String> {
            store
                .search(q, Filter::All, 10)
                .unwrap()
                .into_iter()
                .map(|c| c.content)
                .collect()
        };
        assert_eq!(hits("app:飞书").len(), 2);
        assert_eq!(hits("app:chrome type:link").len(), 1);
        assert_eq!(hits("报销 -草稿 app:飞书"), vec!["报销单 3 月"]);
        assert_eq!(hits("类型:链接"), vec!["https://example.com/报销"]);
        let uuid = store.search("流程", Filter::All, 1).unwrap()[0]
            .uuid
            .clone();
        store.set_pinned(&uuid, true).unwrap();
        assert_eq!(hits("is:收藏"), vec!["报销流程说明"]);
        // 长关键词走全文搜索，同样能和前缀组合
        assert_eq!(hits("流程说明 app:微信").len(), 1);
        assert_eq!(hits("流程说明 app:飞书").len(), 0);
    }

    #[test]
    fn pin_delete_prune() {
        let mut store = temp_store("prune");
        for i in 0..10 {
            store.record(text(&format!("内容 {i}"), "x")).unwrap();
        }
        let all = store.search("", Filter::All, 100).unwrap();
        let oldest = all.last().unwrap().uuid.clone();
        store.set_pinned(&oldest, true).unwrap();
        assert_eq!(store.search("", Filter::Pinned, 10).unwrap().len(), 1);

        // 只保留 3 条未收藏，收藏的那条也要留下
        let removed = store.prune(3).unwrap();
        assert_eq!(removed, 6);
        let left = store.search("", Filter::All, 100).unwrap();
        assert_eq!(left.len(), 4);
        assert!(left.iter().any(|c| c.uuid == oldest));

        // 列表查询截断内容，get() 返回完整内容
        let long = "长".repeat(LIST_CONTENT_CHARS + 100);
        store.record(text(&long, "x")).unwrap();
        let listed = &store.search("", Filter::All, 1).unwrap()[0];
        assert_eq!(listed.content.chars().count(), LIST_CONTENT_CHARS);
        assert_eq!(store.get(&listed.uuid).unwrap().unwrap().content, long);
        let long_uuid = listed.uuid.clone();
        store.delete(&long_uuid).unwrap();

        store.delete(&oldest).unwrap();
        assert_eq!(store.search("", Filter::All, 100).unwrap().len(), 3);
        // 删除后 FTS 索引也要同步
        assert_eq!(store.search("内容", Filter::All, 100).unwrap().len(), 3);
        store.set_pinned(&left[0].uuid, true).unwrap();
        assert_eq!(store.clear_unpinned().unwrap(), 2);
        assert_eq!(store.search("", Filter::All, 100).unwrap().len(), 1);
    }

    #[test]
    fn images_are_stored_as_files() {
        let mut store = temp_store("image");
        let png = vec![1u8, 2, 3, 4];
        store
            .record(NewClip {
                payload: Payload::Image {
                    png: png.clone(),
                    width: 2,
                    height: 1,
                },
                source: None,
                from_self: false,
                rich: Default::default(),
            })
            .unwrap();
        let clip = &store.search("", Filter::Kind(Kind::Image), 10).unwrap()[0];
        let info = clip.image.as_ref().unwrap();
        assert_eq!(std::fs::read(&info.path).unwrap(), png);
        store.delete(&clip.uuid).unwrap();
        assert!(!info.path.exists());
    }

    #[test]
    fn rich_formats_kept_when_recaptured_plain() {
        let mut store = temp_store("rich");
        let rich = RichFormats {
            html: Some("Version:0.9\r\n<b>加粗</b>".as_bytes().to_vec()),
            rtf: Some(br"{\rtf1 {\b bold}}".to_vec()),
        };
        store
            .record(NewClip {
                payload: Payload::Text("加粗".into()),
                source: Some("Word".into()),
                from_self: false,
                rich: rich.clone(),
            })
            .unwrap();
        let clip = &store.search("", Filter::All, 1).unwrap()[0];
        assert!(clip.has_rich);
        assert_eq!(store.rich_formats(&clip.uuid).unwrap(), rich);

        // "粘贴为纯文本"后被重新采集：不带富格式，旧的富格式要保留
        store.record(text("加粗", "Tessel")).unwrap();
        let clip = &store.search("", Filter::All, 1).unwrap()[0];
        assert!(clip.has_rich);
        assert_eq!(store.rich_formats(&clip.uuid).unwrap(), rich);

        // 纯文本记录没有富格式
        store.record(text("普通文本", "记事本")).unwrap();
        let clip = &store.search("普通文本", Filter::All, 1).unwrap()[0];
        assert!(!clip.has_rich);
        assert!(store.rich_formats(&clip.uuid).unwrap().is_empty());
    }

    #[test]
    fn update_text_in_place() {
        let mut store = temp_store("edit");
        store.record(text("旧的会议纪要", "记事本")).unwrap();
        store.record(text("另一条", "记事本")).unwrap();
        store
            .record(NewClip {
                payload: Payload::Text("加粗".into()),
                source: Some("Word".into()),
                from_self: false,
                rich: RichFormats {
                    html: Some(b"<b>x</b>".to_vec()),
                    rtf: None,
                },
            })
            .unwrap();
        let find = |store: &Store, q: &str| store.search(q, Filter::All, 10).unwrap();
        let old = find(&store, "旧的会议")[0].clone();

        // 改成链接：类型重新识别，位置（seq）和 uuid 不变，全文索引同步
        let kind = store
            .update_text(&old.uuid, "https://example.com/新的")
            .unwrap();
        assert_eq!(kind, Some(Kind::Link));
        let all = find(&store, "");
        let edited = all.iter().find(|c| c.uuid == old.uuid).unwrap();
        assert_eq!(edited.seq, old.seq);
        assert_eq!(edited.kind, Kind::Link);
        assert!(find(&store, "旧的会议").is_empty());
        assert_eq!(find(&store, "example")[0].uuid, old.uuid);

        // 富格式和新文本对不上，丢弃
        let rich = find(&store, "加粗")[0].clone();
        assert!(rich.has_rich);
        store.update_text(&rich.uuid, "加粗了").unwrap();
        assert!(!store.get(&rich.uuid).unwrap().unwrap().has_rich);

        // 改成和另一条相同：合并，继承收藏
        let other = find(&store, "另一条")[0].clone();
        store.set_pinned(&other.uuid, true).unwrap();
        store.update_text(&rich.uuid, "另一条").unwrap();
        let all = find(&store, "");
        assert_eq!(all.len(), 2);
        let merged = all.iter().find(|c| c.uuid == rich.uuid).unwrap();
        assert!(merged.pinned);
        // 再次复制同样的内容，命中的是改过的这条
        store.record(text("另一条", "微信")).unwrap();
        assert_eq!(find(&store, "")[0].uuid, rich.uuid);

        // 空内容、不存在的记录：不修改
        assert_eq!(store.update_text(&rich.uuid, "  \n").unwrap(), None);
        assert_eq!(store.update_text("nope", "x").unwrap(), None);
    }

    #[test]
    fn notes_tags_and_pinyin() {
        let mut store = temp_store("notes");
        store.record(text("明天下午的会议纪要", "飞书")).unwrap();
        store.record(text("收货地址：上海市", "微信")).unwrap();
        store.record(text("plain english text", "记事本")).unwrap();
        let hits = |store: &Store, q: &str| -> Vec<String> {
            store
                .search(q, Filter::All, 10)
                .unwrap()
                .into_iter()
                .map(|c| c.content)
                .collect()
        };
        // 拼音首字母、全拼；短词（2 个字母）走 LIKE，长的走全文索引
        assert_eq!(hits(&store, "hyjy"), vec!["明天下午的会议纪要"]);
        assert_eq!(hits(&store, "huiyi"), vec!["明天下午的会议纪要"]);
        assert_eq!(hits(&store, "dz"), vec!["收货地址：上海市"]);
        assert_eq!(hits(&store, "english"), vec!["plain english text"]);

        // 备注：可以搜到，带标签，重新复制同样的内容后备注还在
        let addr = store.search("地址", Filter::All, 1).unwrap()[0].clone();
        store
            .set_note(&addr.uuid, "家里的地址 ＃常用 #快递")
            .unwrap();
        let got = store.get(&addr.uuid).unwrap().unwrap();
        assert_eq!(got.note.as_deref(), Some("家里的地址 #常用 #快递"));
        assert_eq!(hits(&store, "家里"), vec!["收货地址：上海市"]);
        assert_eq!(hits(&store, "家里的地址"), vec!["收货地址：上海市"]);
        assert_eq!(hits(&store, "#快递"), vec!["收货地址：上海市"]);
        assert_eq!(hits(&store, "tag:常用"), vec!["收货地址：上海市"]);
        assert!(hits(&store, "#工作").is_empty());
        store.record(text("收货地址：上海市", "Chrome")).unwrap();
        let again = store.get(&addr.uuid).unwrap().unwrap();
        assert_eq!(again.note, got.note);
        assert_eq!(hits(&store, "家里的地址").len(), 1);

        // 改备注：全文索引同步（旧备注搜不到，新备注搜得到）
        store.set_note(&addr.uuid, "公司前台").unwrap();
        assert!(hits(&store, "家里的地址").is_empty());
        assert_eq!(hits(&store, "公司前台").len(), 1);
        // 删除备注
        store.set_note(&addr.uuid, "   ").unwrap();
        assert_eq!(store.get(&addr.uuid).unwrap().unwrap().note, None);
        assert!(hits(&store, "公司前台").is_empty());

        // 改正文后拼音索引也更新
        let meeting = store.search("hyjy", Filter::All, 1).unwrap()[0].clone();
        store.update_text(&meeting.uuid, "季度报告").unwrap();
        assert!(hits(&store, "hyjy").is_empty());
        assert_eq!(hits(&store, "jdbg"), vec!["季度报告"]);
        // 排除词也看备注
        store.set_note(&meeting.uuid, "草稿").unwrap();
        assert!(hits(&store, "jdbg -草稿").is_empty());
    }

    #[test]
    fn migrates_v2_database() {
        let tmp = TempDir::new("migrate-v2");
        let dir = &tmp.0;
        {
            let conn = Connection::open(dir.join("tessel.db")).unwrap();
            conn.execute_batch(SCHEMA).unwrap();
            conn.execute_batch(MIGRATE_V2).unwrap();
            conn.execute_batch("PRAGMA user_version = 2").unwrap();
            conn.execute(
                "INSERT INTO clips (uuid, kind, content, hash, created_at, last_used_at)
                 VALUES ('u1', 'text', '项目周报草稿', 'h1', 1, 1),
                        ('u2', 'file', 'D:\\资料\\报销单.xlsx', 'h2', 2, 2)",
                [],
            )
            .unwrap();
        }
        let mut store = Store::open(dir).unwrap();
        let version: i32 = store
            .conn
            .query_row("PRAGMA user_version", [], |r| r.get(0))
            .unwrap();
        assert_eq!(version, SCHEMA_VERSION);
        // 旧记录：正文搜索照常，拼音（包括文件名）也能搜
        assert_eq!(store.search("项目周报", Filter::All, 10).unwrap().len(), 1);
        assert_eq!(store.search("xmzb", Filter::All, 10).unwrap().len(), 1);
        assert_eq!(store.search("bxd", Filter::All, 10).unwrap().len(), 1);
        // 迁移后删除、新增都正常（触发器和索引一致）
        store.delete("u1").unwrap();
        assert!(
            store
                .search("项目周报", Filter::All, 10)
                .unwrap()
                .is_empty()
        );
        store.record(text("新的会议", "x")).unwrap();
        assert_eq!(store.search("hy", Filter::All, 10).unwrap().len(), 1);
        // 全文索引内部一致（损坏时这条命令会报错）
        store
            .conn
            .execute(
                "INSERT INTO clip_fts(clip_fts) VALUES ('integrity-check')",
                [],
            )
            .unwrap();
    }

    #[test]
    fn snippets() {
        let mut store = temp_store("snippets");
        for i in 0..5 {
            store.record(text(&format!("普通记录 {i}"), "x")).unwrap();
        }
        let uuid = store
            .create_snippet("您好，今天是 {date}。{cursor}")
            .unwrap()
            .unwrap();
        let s = store.get(&uuid).unwrap().unwrap();
        assert!(s.snippet);
        assert_eq!(s.source, None);
        assert_eq!(store.counts().unwrap().snippets, 1);
        assert_eq!(store.search("", Filter::Snippets, 10).unwrap().len(), 1);
        assert_eq!(store.search("is:片段", Filter::All, 10).unwrap().len(), 1);

        // 再次复制同样的内容：还是片段
        store
            .record(text("您好，今天是 {date}。{cursor}", "记事本"))
            .unwrap();
        assert!(store.get(&uuid).unwrap().unwrap().snippet);
        // 清理时片段保留（和收藏一样）
        assert_eq!(store.prune(2).unwrap(), 3);
        assert_eq!(store.clear_unpinned().unwrap(), 2);
        assert!(store.get(&uuid).unwrap().is_some());
        // 取消片段
        store.set_snippet(&uuid, false).unwrap();
        assert!(!store.get(&uuid).unwrap().unwrap().snippet);
        assert_eq!(store.counts().unwrap().snippets, 0);
        // 空内容不创建
        assert_eq!(store.create_snippet("  ").unwrap(), None);
    }

    #[test]
    fn snippet_slots_validate_assignments() {
        let mut store = temp_store("snippet-slot-assign");
        let first = store.create_snippet("片段一").unwrap().unwrap();
        let second = store.create_snippet("片段二").unwrap().unwrap();
        let plain = store.record(text("普通记录", "x")).unwrap().unwrap();
        let plain = store.uuid_at(plain).unwrap().unwrap();
        let mut expected: [Option<String>; 9] = Default::default();
        assert_eq!(store.snippet_slots().unwrap(), expected);

        assert!(store.set_snippet_slot(&plain, Some(0)).is_err());
        assert!(store.set_snippet_slot(&plain, None).is_err());
        assert!(store.set_snippet_slot("missing", Some(0)).is_err());
        store.set_snippet_slot(&first, Some(0)).unwrap();
        store.set_snippet_slot(&first, Some(0)).unwrap();
        store.set_snippet_slot(&second, Some(8)).unwrap();
        assert!(store.set_snippet_slot(&first, Some(8)).is_err());
        assert!(store.set_snippet_slot(&first, Some(9)).is_err());
        expected[0] = Some(first.clone());
        expected[8] = Some(second.clone());
        assert_eq!(store.snippet_slots().unwrap(), expected);

        store.set_snippet_slot(&second, None).unwrap();
        store.set_snippet_slot(&second, None).unwrap();
        store.set_snippet_slot(&first, Some(8)).unwrap();
        expected[0] = None;
        expected[8] = Some(first);
        assert_eq!(store.snippet_slots().unwrap(), expected);
    }

    #[test]
    fn snippet_slots_follow_clip_lifecycle() {
        let mut store = temp_store("snippet-slot-lifecycle");
        let kept = store.create_snippet("保留的片段").unwrap().unwrap();
        store.set_snippet_slot(&kept, Some(0)).unwrap();
        let seq = store.record(text("保留的片段", "x")).unwrap().unwrap();
        assert_eq!(store.uuid_at(seq).unwrap().as_deref(), Some(kept.as_str()));
        assert_eq!(store.clear_unpinned().unwrap(), 0);
        assert_eq!(
            store.snippet_slots().unwrap()[0].as_deref(),
            Some(kept.as_str())
        );

        let deleted = store.create_snippet("删掉的片段").unwrap().unwrap();
        store.set_snippet_slot(&deleted, Some(1)).unwrap();
        store.delete(&deleted).unwrap();
        assert_eq!(store.snippet_slots().unwrap()[1], None);

        store.set_snippet(&kept, false).unwrap();
        assert_eq!(store.snippet_slots().unwrap()[0], None);
        store.set_snippet(&kept, true).unwrap();
        assert_eq!(store.snippet_slots().unwrap()[0], None);
        store.set_snippet_slot(&kept, Some(1)).unwrap();
        store.set_snippet(&kept, false).unwrap();
        assert_eq!(store.clear_unpinned().unwrap(), 1);
        assert!(store.get(&kept).unwrap().is_none());
        assert!(store.snippet_slots().unwrap().iter().all(Option::is_none));
    }

    #[test]
    fn snippet_slots_migrate_v5_and_persist() {
        let tmp = TempDir::new("snippet-slot-v5");
        let uuid = {
            let mut store = Store::open(&tmp.0).unwrap();
            let uuid = store.create_snippet("旧库片段").unwrap().unwrap();
            store
                .conn
                .execute_batch(
                    "DROP TRIGGER clips_snippet_slot_au;
                     DROP TABLE snippet_slots;
                     PRAGMA user_version = 5;",
                )
                .unwrap();
            uuid
        };
        {
            let mut store = Store::open(&tmp.0).unwrap();
            assert!(store.get(&uuid).unwrap().unwrap().snippet);
            assert!(store.snippet_slots().unwrap().iter().all(Option::is_none));
            store.set_snippet_slot(&uuid, Some(8)).unwrap();
        }
        let store = Store::open(&tmp.0).unwrap();
        let mut expected: [Option<String>; 9] = Default::default();
        expected[8] = Some(uuid);
        assert_eq!(store.snippet_slots().unwrap(), expected);
    }

    #[test]
    fn latest_template_text_skips_newer_ineligible_records() {
        let mut store = temp_store("latest-template-text");
        let content = "正文".repeat(LIST_CONTENT_CHARS / 2 + 1);
        let seq = store.record(text(&content, "x")).unwrap().unwrap();
        let uuid = store.uuid_at(seq).unwrap().unwrap();
        for i in 0..6 {
            store
                .create_snippet(&format!("片段 {i}: {{clipboard}}"))
                .unwrap();
        }
        for payload in [
            Payload::Files(vec!["test.txt".into()]),
            Payload::Image {
                png: vec![1, 2, 3],
                width: 1,
                height: 1,
            },
        ] {
            store
                .record(NewClip {
                    payload,
                    source: None,
                    from_self: false,
                    rich: RichFormats::default(),
                })
                .unwrap();
        }
        let seq = store.record(text("更新的正文", "x")).unwrap().unwrap();
        let newer_uuid = store.uuid_at(seq).unwrap().unwrap();
        assert_eq!(
            store.latest_template_text(&uuid).unwrap().as_deref(),
            Some("更新的正文")
        );
        assert_eq!(
            store.latest_template_text(&newer_uuid).unwrap(),
            Some(content)
        );
        store.delete(&uuid).unwrap();
        assert_eq!(store.latest_template_text(&newer_uuid).unwrap(), None);
    }

    #[test]
    fn ocr_text_is_searchable() {
        let mut store = temp_store("ocr");
        let image = |png: Vec<u8>| NewClip {
            payload: Payload::Image {
                png,
                width: 2,
                height: 1,
            },
            source: Some("截图工具".into()),
            from_self: false,
            rich: Default::default(),
        };
        store.record(image(vec![1, 2, 3])).unwrap();
        store.record(image(vec![4, 5, 6])).unwrap();
        store.record(text("普通文字", "x")).unwrap();
        let pending = store.images_pending_ocr(10).unwrap();
        assert_eq!(pending.len(), 2);
        assert!(pending[0].1.exists());

        let (first, _) = &pending[0];
        store
            .set_ocr(first, "发票号码 INV-2026-0042 金额 128.00")
            .unwrap();
        // 没有文字也要标记为已识别，不会反复识别
        store.set_ocr(&pending[1].0, "").unwrap();
        assert!(store.images_pending_ocr(10).unwrap().is_empty());

        let hits = |q: &str| store.search(q, Filter::All, 10).unwrap();
        assert_eq!(hits("INV-2026")[0].uuid, *first);
        assert_eq!(hits("发票")[0].uuid, *first);
        assert_eq!(hits("fphm")[0].uuid, *first);
        let clip = store.get(first).unwrap().unwrap();
        assert_eq!(
            clip.ocr.as_deref(),
            Some("发票号码 INV-2026-0042 金额 128.00")
        );
        assert_eq!(store.get(&pending[1].0).unwrap().unwrap().ocr, None);

        // 同一张图片再次复制：识别结果保留
        store.record(image(vec![1, 2, 3])).unwrap();
        assert_eq!(store.search("INV-2026", Filter::All, 10).unwrap().len(), 1);
        assert!(store.images_pending_ocr(10).unwrap().is_empty());
    }

    #[test]
    fn migrates_v4_database() {
        let tmp = TempDir::new("migrate-v4");
        let dir = &tmp.0;
        {
            let mut store = Store::open(dir).unwrap();
            store.record(text("旧版本里的会议纪要", "飞书")).unwrap();
            let uuid = store.search("", Filter::All, 1).unwrap()[0].uuid.clone();
            store.set_note(&uuid, "周会 #工作").unwrap();
            // 退回 v4：去掉 ocr 列，按 v4 的表达式重建索引和触发器
            store
                .conn
                .execute_batch(
                    "DROP TRIGGER clips_snippet_slot_au; DROP TABLE snippet_slots;
                     DROP TRIGGER clips_ai; DROP TRIGGER clips_ad; DROP TRIGGER clips_au;
                     ALTER TABLE clips DROP COLUMN ocr;
                     INSERT INTO clip_fts(clip_fts) VALUES ('delete-all');
                     INSERT INTO clip_fts(rowid, content) SELECT seq,
                       substr(content, 1, 20000) || char(10) || coalesce(note, '')
                       || char(10) || coalesce(py, '') FROM clips;
                     PRAGMA user_version = 4;",
                )
                .unwrap();
        }
        let mut store = Store::open(dir).unwrap();
        let hits = |store: &Store, q: &str| store.search(q, Filter::All, 10).unwrap().len();
        assert_eq!(hits(&store, "会议纪要"), 1);
        assert_eq!(hits(&store, "#工作"), 1);
        assert_eq!(hits(&store, "hyjy"), 1);
        store.record(text("新的一条", "x")).unwrap();
        store
            .delete(
                &store.search("会议", Filter::All, 1).unwrap()[0]
                    .uuid
                    .clone(),
            )
            .unwrap();
        assert_eq!(hits(&store, "会议纪要"), 0);
        store
            .conn
            .execute(
                "INSERT INTO clip_fts(clip_fts) VALUES ('integrity-check')",
                [],
            )
            .unwrap();
    }

    #[test]
    fn migrates_v1_database() {
        let tmp = TempDir::new("migrate");
        let dir = &tmp.0;
        {
            // 造一个 v1 数据库（只有 v1 的表结构）并写入一条记录
            let conn = Connection::open(dir.join("tessel.db")).unwrap();
            conn.execute_batch(SCHEMA).unwrap();
            conn.execute_batch("PRAGMA user_version = 1").unwrap();
            conn.execute(
                "INSERT INTO clips (uuid, kind, content, hash, created_at, last_used_at)
                 VALUES ('u1', 'text', '旧版本的记录', 'h1', 1, 1)",
                [],
            )
            .unwrap();
        }
        let store = Store::open(dir).unwrap();
        let version: i32 = store
            .conn
            .query_row("PRAGMA user_version", [], |r| r.get(0))
            .unwrap();
        assert_eq!(version, SCHEMA_VERSION);
        let clips = store.search("旧版本", Filter::All, 10).unwrap();
        assert_eq!(clips.len(), 1);
        assert!(!clips[0].has_rich);
    }
}
