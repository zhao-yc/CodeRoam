use rusqlite::{Connection, OpenFlags, params};
use serde::{Deserialize, Serialize};
use std::{collections::HashSet, fmt, path::Path, time::Duration};

const MAX_VISIBLE_ROWS: u32 = 100;
const MAX_OFFSET: u32 = 10_000;

#[derive(Debug, Clone, Copy, Eq, PartialEq)]
pub enum IndexError {
    BadParams,
    NotFound,
    Unavailable,
}

impl IndexError {
    pub const fn code(self) -> &'static str {
        match self {
            Self::BadParams => "BAD_PARAMS",
            Self::NotFound => "INDEX_NOT_FOUND",
            Self::Unavailable => "INDEX_UNAVAILABLE",
        }
    }
}

impl fmt::Display for IndexError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::BadParams => "聊天列表参数无效",
            Self::NotFound => "未找到 Codex 聊天索引，请先打开桌面客户端",
            Self::Unavailable => "聊天索引暂时不可用",
        })
    }
}

impl std::error::Error for IndexError {}

impl From<rusqlite::Error> for IndexError {
    fn from(_: rusqlite::Error) -> Self {
        Self::Unavailable
    }
}

#[derive(Debug, Deserialize)]
#[serde(default, deny_unknown_fields, rename_all = "camelCase")]
pub struct ListOptions {
    pub limit: u32,
    pub offset: u32,
    pub search: String,
    pub archived: bool,
    pub include_usage: bool,
}

impl Default for ListOptions {
    fn default() -> Self {
        Self {
            limit: 50,
            offset: 0,
            search: String::new(),
            archived: false,
            include_usage: false,
        }
    }
}

impl ListOptions {
    pub fn validate(&self) -> Result<(), IndexError> {
        if !(1..=MAX_VISIBLE_ROWS).contains(&self.limit)
            || self.offset > MAX_OFFSET
            || self.search.encode_utf16().count() > 100
        {
            return Err(IndexError::BadParams);
        }
        Ok(())
    }
}

#[derive(Debug, Deserialize)]
#[serde(default, deny_unknown_fields, rename_all = "camelCase")]
pub struct MentionOptions {
    pub limit: u32,
    pub offset: u32,
    pub search: String,
    pub exclude_thread_id: Option<String>,
}

impl Default for MentionOptions {
    fn default() -> Self {
        Self {
            limit: 30,
            offset: 0,
            search: String::new(),
            exclude_thread_id: None,
        }
    }
}

#[derive(Debug, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ThreadSummary {
    pub id: String,
    pub title: String,
    pub cwd: String,
    pub updated_at: i64,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MentionSummary {
    pub id: String,
    pub title: String,
    pub project_label: String,
    pub updated_at: i64,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct MentionList {
    pub threads: Vec<MentionSummary>,
    pub has_more: bool,
}

pub fn list_threads(home: &Path, options: &ListOptions) -> Result<Vec<ThreadSummary>, IndexError> {
    options.validate()?;
    query(
        home,
        options.archived,
        &options.search,
        options.limit,
        options.offset,
        "",
    )
}

pub fn list_mentions(home: &Path, options: &MentionOptions) -> Result<MentionList, IndexError> {
    if !(1..=MAX_VISIBLE_ROWS).contains(&options.limit)
        || options.offset > MAX_OFFSET
        || options.search.encode_utf16().count() > 100
        || options
            .exclude_thread_id
            .as_deref()
            .is_some_and(|id| id.trim().is_empty() || id.encode_utf16().count() > 200)
    {
        return Err(IndexError::BadParams);
    }
    let mut rows = query(
        home,
        false,
        &options.search,
        options.limit + 1,
        options.offset,
        options.exclude_thread_id.as_deref().unwrap_or_default(),
    )?;
    let has_more = rows.len() > options.limit as usize;
    rows.truncate(options.limit as usize);
    Ok(MentionList {
        threads: rows
            .into_iter()
            .map(|row| MentionSummary {
                id: row.id,
                title: row.title,
                project_label: project_label(&row.cwd).to_owned(),
                updated_at: row.updated_at,
            })
            .collect(),
        has_more,
    })
}

fn project_label(cwd: &str) -> &str {
    cwd.trim_end_matches(['/', '\\'])
        .rsplit(['/', '\\'])
        .next()
        .filter(|name| !name.is_empty())
        .unwrap_or("未指定项目")
}

pub(crate) fn open_index(home: &Path) -> Result<Connection, IndexError> {
    open_readonly(&home.join("state_5.sqlite"), Duration::from_millis(1500))
}

/// 只读打开已核对实例下的固定索引，缺库或符号链接均不尝试创建、修复或跟随。
pub(crate) fn open_readonly(path: &Path, wait: Duration) -> Result<Connection, IndexError> {
    if !path.is_absolute() {
        return Err(IndexError::Unavailable);
    }
    match path.symlink_metadata() {
        Ok(info) if info.is_file() => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Err(IndexError::NotFound);
        }
        _ => return Err(IndexError::Unavailable),
    }
    let db = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_ONLY
            | OpenFlags::SQLITE_OPEN_NO_MUTEX
            | OpenFlags::SQLITE_OPEN_NOFOLLOW,
    )?;
    db.busy_timeout(wait)?;
    db.execute_batch("PRAGMA query_only=ON; PRAGMA trusted_schema=OFF;")?;
    Ok(db)
}

/// 仅从发现器核对的 CODEX_HOME 读取索引。手机只能提供分页和搜索条件。
fn query(
    home: &Path,
    archived: bool,
    search: &str,
    limit: u32,
    offset: u32,
    exclude: &str,
) -> Result<Vec<ThreadSummary>, IndexError> {
    let db = open_index(home)?;
    let columns = {
        let mut columns = db.prepare("PRAGMA table_info(threads)")?;
        columns
            .query_map([], |row| row.get::<_, String>(1))?
            .collect::<Result<HashSet<_>, _>>()?
    };
    let title = if columns.contains("name") {
        "COALESCE(NULLIF(name,''),title)"
    } else {
        "title"
    };
    let time = if columns.contains("updated_at_ms") {
        "COALESCE(updated_at_ms,updated_at*1000)"
    } else {
        "updated_at*1000"
    };
    // 内部审核和子智能体先过滤，再按老客户端的排序和分页读取。
    let mut predicates = vec!["archived=?1", "id<>?2"];
    if columns.contains("thread_source") {
        predicates.push("COALESCE(thread_source,'') NOT IN ('guardian_review','subagent')");
    }
    if columns.contains("source") {
        predicates.push("CASE WHEN json_valid(source) THEN COALESCE(json_type(source,'$.subagent'),'null') = 'null' ELSE 1 END");
    }
    let sql = format!(
        "SELECT id,{title},cwd,{time} FROM threads WHERE {} AND ({title} LIKE ?3 OR cwd LIKE ?3) ORDER BY {time} DESC,id ASC LIMIT ?4 OFFSET ?5",
        predicates.join(" AND ")
    );
    let search = format!("%{search}%");
    let mut statement = db.prepare(&sql)?;
    let records =
        statement.query_map(params![archived, exclude, search, limit, offset], |row| {
            let title: Option<String> = row.get(1)?;
            Ok(ThreadSummary {
                id: row.get(0)?,
                title: title
                    .filter(|title| !title.is_empty())
                    .unwrap_or_else(|| "未命名聊天".to_owned()),
                cwd: row.get::<_, Option<String>>(2)?.unwrap_or_default(),
                updated_at: row.get(3)?,
            })
        })?;
    records
        .collect::<Result<Vec<_>, _>>()
        .map_err(IndexError::from)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{fs, path::PathBuf};

    struct Fixture(PathBuf);
    impl Fixture {
        fn new() -> Self {
            let path =
                std::env::temp_dir().join(format!("coderoam-index-{}", uuid::Uuid::new_v4()));
            fs::create_dir(&path).unwrap();
            Self(path)
        }
    }
    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = fs::remove_file(self.0.join("state_5.sqlite"));
            let _ = fs::remove_dir(&self.0);
        }
    }

    #[test]
    fn current_index_filters_internal_threads_before_pagination() {
        let home = Fixture::new();
        let index = Connection::open(home.0.join("state_5.sqlite")).unwrap();
        index.execute_batch(
            "CREATE TABLE threads(id,title,name,cwd,updated_at,updated_at_ms,archived,thread_source,source);
             INSERT INTO threads VALUES
             ('01','初始标题','新标题','/workspace/demo',1,9000,0,'','cli'),
             ('02','普通标题',NULL,'/workspace/second',2,NULL,0,NULL,'{}'),
             ('03','已归档',NULL,'/workspace/demo',20,NULL,1,'','cli'),
             ('04','内部审核',NULL,'/workspace/demo',30,NULL,0,'guardian_review','cli'),
             ('05','旧子对话',NULL,'/workspace/demo',40,NULL,0,NULL,'{\"subagent\":{}}');",
        ).unwrap();
        drop(index);
        let new = list_threads(
            &home.0,
            &ListOptions {
                limit: 1,
                ..ListOptions::default()
            },
        )
        .unwrap();
        assert_eq!(new[0].id, "01");
        assert_eq!(new[0].title, "新标题");
        assert_eq!(new[0].updated_at, 9000);
        let archived = list_threads(
            &home.0,
            &ListOptions {
                archived: true,
                ..ListOptions::default()
            },
        )
        .unwrap();
        assert_eq!(archived[0].id, "03");
        let mention = list_mentions(
            &home.0,
            &MentionOptions {
                exclude_thread_id: Some("01".into()),
                ..MentionOptions::default()
            },
        )
        .unwrap();
        assert_eq!(mention.threads.len(), 1);
        assert_eq!(mention.threads[0].project_label, "second");
        assert!(!mention.has_more);
    }

    #[test]
    fn old_index_supports_search_and_seconds_without_new_columns() {
        let home = Fixture::new();
        let index = Connection::open(home.0.join("state_5.sqlite")).unwrap();
        index.execute_batch("CREATE TABLE threads(id,title,cwd,updated_at,archived);
            INSERT INTO threads VALUES ('01','无关','E:\\workspace\\demo',23,0),('02','项目','E:\\workspace\\reference',20,0);").unwrap();
        drop(index);
        let options = ListOptions {
            search: "demo".into(),
            ..ListOptions::default()
        };
        let list = list_threads(&home.0, &options).unwrap();
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].updated_at, 23_000);
        let mentions = list_mentions(
            &home.0,
            &MentionOptions {
                limit: 1,
                ..MentionOptions::default()
            },
        )
        .unwrap();
        assert!(mentions.has_more);
        assert_eq!(mentions.threads[0].project_label, "demo");
    }
}
