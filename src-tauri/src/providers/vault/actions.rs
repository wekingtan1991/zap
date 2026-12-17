//! 账号库动作分发（P3.2）：从 vault.rs 的巨型 match 拆出的动作函数表。
//! 每个动作一个私有函数，顶层 action() 只做 dispatch；行为与拆分前逐分支等价，
//! 尤其保留 begin_self_copy → copy_text_private → bump 的顺序、密码延时清空
//! 的序列号比对，以及 delete 的双缓存失效顺序。对外仍由 vault::action 导出。

use rusqlite::{Connection, params};

use super::*;
use crate::providers::{clipboard, totp};

/// 复制类动作刷「最近使用」排序（未置顶条目自然前移）
fn bump(conn: &Connection, id: i64) {
    let _ = conn.execute(
        "UPDATE accounts SET updated_at=?1 WHERE id=?2",
        params![now_ms(), id],
    );
}

/// 可复制字段：SQL 与文案都由内部枚举给出，不接收外部字符串，零动态 SQL。
#[derive(Clone, Copy)]
enum CopyColumn {
    Username,
    Url,
    Notes,
}

impl CopyColumn {
    fn sql(self) -> &'static str {
        match self {
            Self::Username => "SELECT username FROM accounts WHERE id=?1",
            Self::Url => "SELECT url FROM accounts WHERE id=?1",
            Self::Notes => "SELECT notes FROM accounts WHERE id=?1",
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::Username => "用户名",
            Self::Url => "网址",
            Self::Notes => "备注",
        }
    }
}

/// username / url_copy / notes 三分支的同构读取（#25 锁内纪律）：
/// 锁内只查出列值，抑制剪贴板历史、受保护复制与刷最近使用都在锁外。
/// 用户名与密码成对泄露才是完整凭证（评审 P1-13），备注可能含敏感信息，
/// 三者都走与密码相同的受保护通道。
fn read_col(conn: &Connection, id: i64, col: CopyColumn) -> Result<String, String> {
    conn.query_row(col.sql(), params![id], |r| r.get(0))
        .map_err(|e| e.to_string())
}

/// 锁外执行的动作产物（#25 锁内纪律）
///
/// 锁内阶段只取字段或密文（纯 DB 点查），DPAPI 解密与剪贴板复制在锁外做：
/// 剪贴板写入退避最长约 370ms，锁内做会把共享连接按住 370ms，期间搜索与
/// 其它点击全部排队（#20 记录的「点了没反应」）。
#[derive(Debug)]
pub enum Prepared {
    /// 用户名/网址/备注明文值 + 反馈标签
    Value { value: String, label: &'static str },
    /// 密码密文（锁外解密 + 受保护复制 + 延时清空）
    Password { enc: String },
    /// TOTP 密钥密文（锁外解密 + 出码 + 复制）
    TotpCopy { enc: String },
    /// TOTP 密钥密文（锁外解密 + 只出码不复制）
    TotpShow { enc: String },
    /// 密码密文（锁外解密，只展示）
    Reveal { enc: String },
}

/// 锁外阶段的产出：回给前端的文案 + 后续动作标记
#[derive(Debug)]
pub struct Outcome {
    /// 回给前端的反馈文案（显式查看与出码时是内容本身）
    pub message: String,
    /// 是否要刷「最近使用」排序（复制类要，出码与显式查看不要）
    pub bump: bool,
    /// 密码延时清空用的明文（清空由调用方在 bump 之后触发，保持旧实现的顺序）
    pub clear_plain: Option<String>,
}

/// 动作是否走锁外两段式（复制与解密类）；写类与未知动作留在锁内
pub fn is_two_phase(action: &str) -> bool {
    matches!(
        action,
        "username" | "url_copy" | "notes" | "password" | "totp" | "totp_copy" | "reveal"
    )
}

/// 锁内阶段：只做纯 DB 读。未知动作在此拒绝（文案与旧 action() 一致）
pub fn prepare(conn: &Connection, id: i64, action: &str) -> Result<Prepared, String> {
    match action {
        "username" => Ok(Prepared::Value {
            value: read_col(conn, id, CopyColumn::Username)?,
            label: CopyColumn::Username.label(),
        }),
        "url_copy" => Ok(Prepared::Value {
            value: read_col(conn, id, CopyColumn::Url)?,
            label: CopyColumn::Url.label(),
        }),
        "notes" => Ok(Prepared::Value {
            value: read_col(conn, id, CopyColumn::Notes)?,
            label: CopyColumn::Notes.label(),
        }),
        "password" => Ok(Prepared::Password {
            enc: read_password_enc(conn, id)?,
        }),
        "totp" => Ok(Prepared::TotpShow {
            enc: read_totp_enc(conn, id)?,
        }),
        "totp_copy" => Ok(Prepared::TotpCopy {
            enc: read_totp_enc(conn, id)?,
        }),
        "reveal" => Ok(Prepared::Reveal {
            enc: read_password_enc(conn, id)?,
        }),
        _ => Err("未知操作".into()),
    }
}

/// 锁外阶段：解密与剪贴板复制（不持连接锁）
pub fn execute(p: Prepared, pwd_clear_secs: i64) -> Result<Outcome, String> {
    match p {
        Prepared::Value { value, label } => {
            clipboard::begin_self_copy();
            copy_text_private(&value)?;
            Ok(Outcome {
                message: format!("{label}已复制"),
                bump: true,
                clear_plain: None,
            })
        }
        Prepared::Password { enc } => {
            let plain = dpapi::decrypt(&enc)?;
            clipboard::begin_self_copy();
            copy_text_private(&plain)?;
            Ok(Outcome {
                message: password_feedback(pwd_clear_secs),
                bump: true,
                clear_plain: Some(plain),
            })
        }
        Prepared::TotpCopy { enc } => {
            let code = totp_code(&enc)?;
            clipboard::begin_self_copy();
            copy_text_private(&code)?;
            Ok(Outcome {
                message: "验证码已复制".into(),
                bump: true,
                clear_plain: None,
            })
        }
        Prepared::TotpShow { enc } => {
            let code = totp_code(&enc)?;
            Ok(Outcome {
                message: code,
                bump: false,
                clear_plain: None,
            })
        }
        Prepared::Reveal { enc } => {
            let plain = dpapi::decrypt(&enc)?;
            Ok(Outcome {
                message: plain,
                bump: false,
                clear_plain: None,
            })
        }
    }
}

/// 密码密文读取（锁内）：只取密文，解密在锁外
fn read_password_enc(conn: &Connection, id: i64) -> Result<String, String> {
    conn.query_row(
        "SELECT password_enc FROM accounts WHERE id=?1",
        params![id],
        |r| r.get(0),
    )
    .map_err(|e| e.to_string())
}

/// TOTP 密钥密文读取（锁内）：只取密文，解密与出码在锁外
fn read_totp_enc(conn: &Connection, id: i64) -> Result<String, String> {
    conn.query_row(
        "SELECT totp_enc FROM accounts WHERE id=?1",
        params![id],
        |r| r.get(0),
    )
    .map_err(|e| e.to_string())
}

/// TOTP 出码：密文 → 明文密钥 → 当前码（未配置时统一报错）
fn totp_code(enc: &str) -> Result<String, String> {
    let secret = totp_plain(enc)?;
    if secret.is_empty() {
        return Err("该账号未配置 TOTP".into());
    }
    totp::current_code(&secret)
}

/// 刷「最近使用」排序（复制类动作做，未置顶条目自然前移）
pub fn bump_used(conn: &Connection, id: i64) {
    bump(conn, id);
}

/// 密码复制反馈文案：抽出成纯函数，便于单测锁住 0 / >0 两条分叉。
fn password_feedback(pwd_clear_secs: i64) -> String {
    if pwd_clear_secs > 0 {
        format!("密码已复制，{pwd_clear_secs} 秒后自动清除")
    } else {
        "密码已复制".into()
    }
}

/// 返回网址本身：前端「打开网址」流拿它作 open_item 的 target
///（与 "url_copy" 是两个消费方，2026-11-04 P1 拆分）
fn read_url(conn: &Connection, id: i64) -> Result<String, String> {
    let url: String = conn
        .query_row("SELECT url FROM accounts WHERE id=?1", params![id], |r| {
            r.get(0)
        })
        .map_err(|e| e.to_string())?;
    bump(conn, id);
    Ok(url)
}

fn toggle_pin(conn: &Connection, id: i64) -> Result<String, String> {
    let pinned: i64 = conn
        .query_row(
            "SELECT pinned FROM accounts WHERE id=?1",
            params![id],
            |r| r.get(0),
        )
        .map_err(|e| e.to_string())?;
    let next = if pinned == 1 { 0 } else { 1 };
    conn.execute(
        "UPDATE accounts SET pinned=?1 WHERE id=?2",
        params![next, id],
    )
    .map_err(|e| e.to_string())?;
    Ok(if next == 1 {
        "已置顶".into()
    } else {
        "已取消置顶".into()
    })
}

fn delete_account(conn: &Connection, id: i64) -> Result<String, String> {
    conn.execute("DELETE FROM accounts WHERE id=?1", params![id])
        .map_err(|e| e.to_string())?;
    // 密码集必须同步失效（2026-11-04 P1）：只失效形态缓存会让已删
    // 密码继续抑制剪贴板入库——从历史翻不出、入库又静默失败，双向都错
    invalidate_forms_cache();
    invalidate_password_cache();
    Ok("已删除".into())
}

/// 动作分发。复制动作统一抑制剪贴板历史；密码只在显式查看时返回明文。
///
/// #25 锁内纪律：复制与解密类动作走两段式（prepare 锁内取字段或密文 →
/// execute 锁外解密与复制 → bump 短锁刷排序）。此入口把两段合成一步执行，
/// 供既有单测与仍在锁内的调用方使用；生产路径（engine facade）分两段调用，
/// 剪贴板重试不再占着共享连接。
pub fn action(
    conn: &Connection,
    id: i64,
    action: &str,
    pwd_clear_secs: i64,
) -> Result<String, String> {
    if is_two_phase(action) {
        let prepared = prepare(conn, id, action)?;
        let outcome = execute(prepared, pwd_clear_secs)?;
        if outcome.bump {
            bump(conn, id);
        }
        if let Some(plain) = outcome.clear_plain {
            // 延时清空：复制完成后立刻取序列号，清空时序列号未变才清
            // （不覆盖用户的新复制），顺序与旧实现一致
            schedule_clear(plain, clipboard_seq(), pwd_clear_secs);
        }
        return Ok(outcome.message);
    }
    match action {
        "url" => read_url(conn, id),
        "pin" => toggle_pin(conn, id),
        "delete" => delete_account(conn, id),
        _ => Err("未知操作".into()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// P3.2 回归锁：抽公共函数后，SQL 与文案的配对不能错位
    #[test]
    fn 复制字段查询与文案一一对应() {
        let cases = [
            (CopyColumn::Username, "username", "用户名"),
            (CopyColumn::Url, "url", "网址"),
            (CopyColumn::Notes, "notes", "备注"),
        ];
        for (col, column, label) in cases {
            assert_eq!(
                col.sql(),
                format!("SELECT {column} FROM accounts WHERE id=?1").as_str()
            );
            assert_eq!(format!("{}已复制", col.label()), format!("{label}已复制"));
        }
    }

    #[test]
    fn 密码复制文案按清空秒数分叉() {
        assert_eq!(password_feedback(0), "密码已复制");
        assert_eq!(password_feedback(45), "密码已复制，45 秒后自动清除");
    }

    /// P3.2 回归锁：10 个动作都有分派（不建表，已知动作应报库错误而不是
    /// 「未知操作」），未知动作仍被拒。
    #[test]
    fn 动作分派不漏分支且未知动作被拒() {
        let conn = Connection::open_in_memory().unwrap();
        for a in [
            "username",
            "password",
            "url",
            "url_copy",
            "notes",
            "reveal",
            "totp",
            "totp_copy",
            "pin",
            "delete",
        ] {
            let err = action(&conn, 1, a, 0).unwrap_err();
            assert_ne!(err, "未知操作", "动作 {a} 漏了分派");
        }
        assert_eq!(action(&conn, 1, "nope", 0).unwrap_err(), "未知操作");
    }
}
