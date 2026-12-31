//! 履歴の永続化 (SQLite) — **design.md R4 の本実装**。
//!
//! # なぜ「注入前に」書くのか
//!
//! R4 の要求は「生転写・整形結果・音声メタを**注入前に**永続化する」こと。
//! 注入は最も壊れやすい工程 (フォーカスが変わる、クリップボードを奪われる、
//! 昇格アプリで弾かれる) で、そこで失敗したときに発話が消えるのが最悪の結末。
//! 先に書いておけば、貼付が不達でも履歴から取り出せる。
//!
//! # 失敗しても止めない、ただし黙らない
//!
//! DB の書き込み失敗でパイプラインを止めない (発話が消える方が悪い)。
//! ただし、読めないのを「空」と取り違えると、上書きで台帳が静かに壊れるので、
//! **失敗を「空」に化けさせない**:
//!
//! - 読み出しに失敗したら `Err` を返す。空の `Vec` を返してはいけない
//!   (UI が「履歴 0 件」と表示し、ユーザーは消えたと信じる)。
//! - 書き込みに失敗したら呼び出し側へ伝え、WAV 退避とエラー通知に落とす。
//! - 全消去はユーザーの明示操作でのみ行い、失敗を握り潰さない。
//!
//! # WAV は DB 行と運命共同体
//!
//! 退避した WAV (`failed/*.wav` と隣の `*.json`) は、**それを指す行が所有する**。
//! この不変条件を崩すと、片方だけが残って打ち消し合う:
//!
//! - 行だけ消してファイルを残す → 起動時の取り込みが「知らないファイル」として
//!   再登録し、**削除したはずの履歴が復活する**。全消去も嘘になる。
//! - ファイルだけ消して行を残す → 再転写ボタンが永久に失敗する。
//!
//! したがって:
//!
//! 1. **`wav_path` を持つ行は、そのファイルの持ち主**。削除 (単体・全消去) は
//!    先にファイルを消し、消せたものだけ行を消す。消せなければ行を残す
//!    (「消したつもりで残っている」を作らない)。
//! 2. **`wav_path` を持つ行は保持期限で消さない**。まだ回収されていない
//!    データであり、消せば取り込み → 削除の無限ループになる。
//! 3. **再転写に成功したら、テキストを書いてからファイルを消し、
//!    最後に `wav_path` を NULL にする**。
//!    通常の録音と同じ状態へ収束させ、以後は保持期限の対象になる。
//!    ファイルを消せなかった場合は所有権 (`wav_path`) を保持したままにする —
//!    テキストは守られ、孤児ファイルも生まれない。
//!
//! # 接続の持ち方
//!
//! 接続はプールせず、操作ごとに開いて閉じる短命接続にする。
//! 録音の書き込みはファイナライズワーカー 1 本に直列化されており、
//! UI コマンドからは短い問い合わせと削除だけなので、
//! ロックを跨いで持ち回る利点がない。

use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

use rusqlite::{params, Connection, OptionalExtension, Transaction, TransactionBehavior};
use serde::Serialize;

/// スキーマのバージョン。`PRAGMA user_version` で管理する。
const SCHEMA_VERSION: i64 = 3;

/// 履歴操作のエラー。
#[derive(Debug)]
pub enum HistoryError {
    /// DB を開けない (パス・権限・破損)。
    Open(String),
    /// スキーマの作成・移行に失敗。
    Migrate(String),
    /// クエリの実行に失敗。
    Query(String),
}

impl std::fmt::Display for HistoryError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            HistoryError::Open(e) => write!(f, "履歴データベースを開けません: {e}"),
            HistoryError::Migrate(e) => write!(f, "履歴データベースの初期化に失敗しました: {e}"),
            HistoryError::Query(e) => write!(f, "履歴データベースの操作に失敗しました: {e}"),
        }
    }
}

impl std::error::Error for HistoryError {}

/// 整形の結末を DB に入れるための文字列。
///
/// [`crate::pipeline::FormatOutcome`] と 1 対 1 だが、DB のスキーマを
/// Rust の enum 定義に引きずられないよう、変換をここに閉じ込める。
pub const OUTCOME_FORMATTED: &str = "formatted";
pub const OUTCOME_RAW_FALLBACK: &str = "raw_fallback";
/// 主 (Gemini) を採らず、**控えが整形した**行。
///
/// `formatted` とも `raw_fallback` とも別の値にする — 整形はできているので
/// 劣化ではないが、主が落ちた日を後から数えられないと 2026-09-05 の
/// 「7 件すべて生転写」のような障害に気づけない。
///
/// **落ちた回だけを数えるときは `format_skip_kind = 'failed'` で絞る。**
/// 同時方式では、主が健全でも待ち期限を過ぎただけの回がここに入る。
/// 値は [`crate::pipeline::FormatOutcome`] の serde 判別子と揃えてある。
pub const OUTCOME_FALLBACK_FORMATTED: &str = "fallback_formatted";
pub const OUTCOME_DISABLED: &str = "disabled";
/// STT がまだ通っていない行 (失敗 WAV の取り込み)。
pub const OUTCOME_UNTRANSCRIBED: &str = "untranscribed";

/// 履歴へ書く 1 件分 (注入前の状態)。
#[derive(Debug, Clone)]
pub struct SessionDraft {
    pub started_at_ms: u64,
    pub duration_ms: u64,
    pub target_process: String,
    pub target_hwnd: isize,
    pub raw_text: Option<String>,
    pub formatted_text: Option<String>,
    pub outcome: String,
    pub outcome_reason: Option<String>,
    pub stt_ms: Option<u64>,
    pub format_ms: Option<u64>,
    /// 未転写行のみ。再転写に使う WAV のパス。
    pub wav_path: Option<String>,
    /// 適用された文体プロファイルの印 ([`crate::style::history_label`])。
    ///
    /// `None` は「記録していない」(版 2 より前の行 / 対象外の経路)、
    /// `Some("")` は「どれにも当たらなかった」。**この 2 つを同じにしない** —
    /// 「プロファイルが無いアプリ」を数えたいのに、古い行まで
    /// 未一致として混ざると、拡充の効果が測れなくなる。
    pub style_profile: Option<String>,
    /// 採用した整形の提供元 ([`crate::config::FormatProvider::id`])。
    ///
    /// `None` は、整形の結果を採用していない行と、版 3 より前の行。
    /// 版 3 より前の `fallback_formatted` は Groq か OpenRouter だが、
    /// どちらかは分からない。**推測で埋めない。**
    pub format_provider: Option<String>,
    /// 主を採らなかった理由の種類 ([`crate::race::SkipKind::id`])。
    ///
    /// `None` は、主を採用した行・整形していない行と、版 3 より前の行。
    pub format_skip_kind: Option<String>,
}

/// 再転写の結果 (更新用のまとまり)。
#[derive(Debug, Clone)]
pub struct TranscriptionUpdate<'a> {
    pub raw_text: &'a str,
    pub formatted_text: &'a str,
    pub outcome: &'a str,
    pub outcome_reason: Option<&'a str>,
    pub stt_ms: u64,
    pub format_ms: u64,
    /// [`SessionDraft::format_provider`]。
    pub format_provider: Option<&'a str>,
    /// [`SessionDraft::format_skip_kind`]。
    pub format_skip_kind: Option<&'a str>,
}

/// UI へ返す 1 行。
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct SessionRow {
    pub id: i64,
    pub started_at_ms: u64,
    pub duration_ms: u64,
    pub target_process: String,
    pub target_hwnd: i64,
    pub raw_text: Option<String>,
    pub formatted_text: Option<String>,
    pub outcome: String,
    pub outcome_reason: Option<String>,
    pub stt_ms: Option<u64>,
    pub format_ms: Option<u64>,
    pub inject_outcome: Option<String>,
    pub clipboard_state: Option<String>,
    /// 未転写行かどうか (再転写ボタンの出し分け)。
    pub has_audio: bool,
    pub created_at_ms: u64,
    /// 適用された文体プロファイル ([`SessionDraft::style_profile`] と同じ意味)。
    pub style_profile: Option<String>,
    /// 採用した整形の提供元 ([`SessionDraft::format_provider`] と同じ意味)。
    pub format_provider: Option<String>,
    /// 主を採らなかった理由の種類 ([`SessionDraft::format_skip_kind`] と同じ意味)。
    pub format_skip_kind: Option<String>,
}

/// ダッシュボード用の日次集計。
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct DailyStat {
    /// 日付 (YYYY-MM-DD)。
    pub date: String,
    /// その日の総文字数。
    pub chars: u64,
    /// その日のセッション数。
    pub sessions: u64,
    /// その日の総録音時間 (ms)。
    pub recording_time_ms: u64,
}

/// ダッシュボード用の集計統計。
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct DashboardStats {
    /// 全期間の総文字数。
    pub total_chars: u64,
    /// 全期間の総セッション数。
    pub total_sessions: u64,
    /// 全期間の総録音時間 (ms)。
    pub total_recording_time_ms: u64,
    /// 節約時間 (ms)。total_chars / typing_speed_chars_per_min * 60000 - total_recording_time_ms
    pub time_saved_ms: i64,
    /// 日次集計 (新しい順)。
    pub daily_stats: Vec<DailyStat>,
}

impl SessionRow {
    /// 再貼付・コピーに使うテキスト (整形後があればそれ、無ければ生転写)。
    pub fn text(&self) -> Option<&str> {
        self.formatted_text
            .as_deref()
            .filter(|s| !s.is_empty())
            .or(self.raw_text.as_deref())
    }
}

/// 履歴ストア。
pub struct HistoryStore {
    path: PathBuf,
}

impl HistoryStore {
    pub fn new(path: PathBuf) -> Self {
        Self { path }
    }

    /// 操作ごとの短命接続を開く。スキーマが古ければ、ここで移行する。
    ///
    /// 移行を起動時の 1 回だけにすると、そのとき失敗した (ロック・ディスク不足)
    /// 起動では、列が足りないまま保存が失敗し続ける。版を読むだけなら
    /// 接続を開くのに比べて無視できるので、毎回確かめて試し直す。
    ///
    /// **新しすぎる版はここでは拒まない。** 知らせるのは
    /// [`HistoryStore::initialize`] の役目で、旧版へ戻した人の保存と一覧まで
    /// 止めない (足りない列は無いので動く)。
    fn connect(&self) -> Result<Connection, HistoryError> {
        if let Some(parent) = self.path.parent() {
            std::fs::create_dir_all(parent).map_err(|e| {
                HistoryError::Open(format!("{} を作成できません: {e}", parent.display()))
            })?;
        }
        let conn = Connection::open(&self.path).map_err(|e| HistoryError::Open(e.to_string()))?;
        // 書き込み中の読み取りを止めないための設定。
        conn.pragma_update(None, "journal_mode", "WAL")
            .map_err(|e| HistoryError::Open(e.to_string()))?;
        conn.pragma_update(None, "foreign_keys", "ON")
            .map_err(|e| HistoryError::Open(e.to_string()))?;
        // 他の接続が書いている間、少し待つ (即エラーにしない)。
        conn.busy_timeout(std::time::Duration::from_secs(5))
            .map_err(|e| HistoryError::Open(e.to_string()))?;
        if schema_version(&conn)? < SCHEMA_VERSION {
            migrate(&conn)?;
        }
        Ok(conn)
    }

    /// スキーマを作成・移行し、扱える版かを確かめる。起動時に呼ぶ。
    ///
    /// このアプリより新しい版なら `Err`。
    pub fn initialize(&self) -> Result<(), HistoryError> {
        let version = schema_version(&self.connect()?)?;
        if version > SCHEMA_VERSION {
            return Err(HistoryError::Migrate(format!(
                "履歴データベースの版 ({version}) がこのアプリ ({SCHEMA_VERSION}) より新しいため開けません"
            )));
        }
        Ok(())
    }

    /// 注入前の 1 件を書く。戻り値は行 ID。
    pub fn insert(&self, draft: &SessionDraft) -> Result<i64, HistoryError> {
        let conn = self.connect()?;
        conn.execute(
            "INSERT INTO sessions (
                 started_at_ms, duration_ms, target_process, target_hwnd,
                 raw_text, formatted_text, outcome, outcome_reason,
                 stt_ms, format_ms, wav_path, created_at_ms, style_profile,
                 format_provider, format_skip_kind
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15)",
            params![
                draft.started_at_ms as i64,
                draft.duration_ms as i64,
                draft.target_process,
                draft.target_hwnd as i64,
                draft.raw_text,
                draft.formatted_text,
                draft.outcome,
                draft.outcome_reason,
                draft.stt_ms.map(|v| v as i64),
                draft.format_ms.map(|v| v as i64),
                draft.wav_path,
                now_ms() as i64,
                draft.style_profile,
                draft.format_provider,
                draft.format_skip_kind,
            ],
        )
        .map_err(|e| HistoryError::Query(e.to_string()))?;
        Ok(conn.last_insert_rowid())
    }

    /// 失敗 WAV を「未転写」行として取り込む。
    ///
    /// 同じ `wav_path` が既にあれば何もせず `Ok(None)` を返す
    /// (起動のたびに重複行が増えないように、部分ユニークインデックスで担保)。
    pub fn insert_untranscribed(&self, draft: &SessionDraft) -> Result<Option<i64>, HistoryError> {
        let Some(wav_path) = draft.wav_path.as_deref() else {
            return Err(HistoryError::Query(
                "未転写行には wav_path が必要です".to_string(),
            ));
        };
        let conn = self.connect()?;
        let existing: Option<i64> = conn
            .query_row(
                "SELECT id FROM sessions WHERE wav_path = ?1",
                params![wav_path],
                |row| row.get(0),
            )
            .optional()
            .map_err(|e| HistoryError::Query(e.to_string()))?;
        if existing.is_some() {
            return Ok(None);
        }
        drop(conn);
        self.insert(draft).map(Some)
    }

    /// 注入の結果を後から書き足す (R4: 挿入は注入前、結果は注入後)。
    pub fn update_injection(
        &self,
        id: i64,
        inject_outcome: &str,
        clipboard_state: &str,
    ) -> Result<(), HistoryError> {
        let conn = self.connect()?;
        conn.execute(
            "UPDATE sessions SET inject_outcome = ?2, clipboard_state = ?3 WHERE id = ?1",
            params![id, inject_outcome, clipboard_state],
        )
        .map_err(|e| HistoryError::Query(e.to_string()))?;
        Ok(())
    }

    /// 再転写の結果で行を更新し、**用済みの WAV を手放す**。
    ///
    /// 退避 WAV を削除して `wav_path` を NULL にし、通常の録音と同じ状態へ
    /// 収束させる。そうしないと「保持期限で行が消える → 残ったファイルが
    /// 未転写として再登録される」ループで、回収したテキストが失われる。
    ///
    /// # 順序が要点
    ///
    /// 1. テキストを書く (`wav_path` には触れない)
    /// 2. ファイルを消す
    /// 3. `wav_path` を NULL にする
    ///
    /// 先にファイルを消すと、1 の失敗 (ディスク不足・ロック) で録音も
    /// テキストも残らない。3 を 1 と一緒に行うと、2 の失敗で持ち主のいない
    /// ファイルが残る。この順なら、どこで止まってもテキストか録音のどちらかは
    /// 残り、行がファイルの持ち主であり続ける。
    ///
    /// 1 の後で止まった行は、[`HistoryStore::release_transcribed_audio`] が
    /// 次の起動で片付ける。ここではエラーにしない (テキストは守られている)。
    ///
    /// 戻り値は更新した行数。**0 なら行が消えている** (処理中に削除された)。
    /// 呼び出し側は 0 を黙って捨てず、結果が行き場を失ったことを知らせること。
    pub fn update_transcription(
        &self,
        id: i64,
        update: &TranscriptionUpdate<'_>,
    ) -> Result<u64, HistoryError> {
        let TranscriptionUpdate {
            raw_text,
            formatted_text,
            outcome,
            outcome_reason,
            stt_ms,
            format_ms,
            format_provider,
            format_skip_kind,
        } = update;
        let updated = self
            .connect()?
            .execute(
                "UPDATE sessions
                    SET raw_text = ?2, formatted_text = ?3, outcome = ?4,
                        outcome_reason = ?5, stt_ms = ?6, format_ms = ?7,
                        format_provider = ?8, format_skip_kind = ?9
                  WHERE id = ?1",
                params![
                    id,
                    raw_text,
                    formatted_text,
                    outcome,
                    outcome_reason,
                    *stt_ms as i64,
                    *format_ms as i64,
                    format_provider,
                    format_skip_kind
                ],
            )
            .map_err(|e| HistoryError::Query(e.to_string()))? as u64;

        if updated > 0 {
            if let Err(e) = self.release_audio(id) {
                log::warn!("再転写後の録音を手放せません (履歴 #{id}): {e}");
            }
        }
        Ok(updated)
    }

    /// 行が持っている WAV を消し、消せたら `wav_path` を NULL にする。
    ///
    /// **テキストを書き終えた行にだけ使うこと。** 録音は戻らない。
    ///
    /// ファイルを消せなければ `Ok(false)`。`wav_path` は残す —
    /// 外すと持ち主のいないファイルになる。`Err` は DB の失敗だけ。
    fn release_audio(&self, id: i64) -> Result<bool, HistoryError> {
        let Some(path) = self.wav_path(id)? else {
            return Ok(true);
        };
        if let Err(e) = remove_wav_files(&path) {
            log::warn!("再転写を終えた録音を削除できません (履歴 #{id}): {e}");
            return Ok(false);
        }
        self.connect()?
            .execute(
                "UPDATE sessions SET wav_path = NULL WHERE id = ?1",
                params![id],
            )
            .map_err(|e| HistoryError::Query(e.to_string()))?;
        Ok(true)
    }

    /// テキストを回収済みなのに WAV を手放せていない行を片付ける。
    ///
    /// [`HistoryStore::update_transcription`] が途中で止まった分の続き。
    /// 残すと、録音がディスクに残り続け、行も保持期限で消えない。
    ///
    /// 戻り値は手放せた件数。消せないファイルは飛ばして次の起動に回す。
    /// DB の失敗はその場で `Err` にする (残りも同じ理由で失敗し、
    /// 1 件ごとにロックを待つことになる)。
    pub fn release_transcribed_audio(&self) -> Result<usize, HistoryError> {
        let ids = {
            let conn = self.connect()?;
            let mut stmt = conn
                .prepare("SELECT id FROM sessions WHERE wav_path IS NOT NULL AND outcome <> ?1")
                .map_err(|e| HistoryError::Query(e.to_string()))?;
            let ids = stmt
                .query_map(params![OUTCOME_UNTRANSCRIBED], |row| row.get::<_, i64>(0))
                .map_err(|e| HistoryError::Query(e.to_string()))?
                .collect::<Result<Vec<_>, _>>()
                .map_err(|e| HistoryError::Query(e.to_string()))?;
            ids
        };
        let mut released = 0;
        for id in ids {
            if self.release_audio(id)? {
                released += 1;
            }
        }
        Ok(released)
    }

    /// 検索語を LIKE パターンへ変換する。
    ///
    /// `%` と `_` は LIKE のワイルドカード。ユーザーが「50%」や「a_b」を
    /// 探したときに全件マッチしないよう、`ESCAPE` 付きで無害化する。
    /// バインドパラメータは維持する (文字列連結で SQL を組まない)。
    pub fn like_pattern(query: &str) -> String {
        let mut escaped = String::with_capacity(query.len() + 2);
        for ch in query.chars() {
            // エスケープ文字自身も含めて 3 種を退避する。
            if matches!(ch, '\\' | '%' | '_') {
                escaped.push('\\');
            }
            escaped.push(ch);
        }
        format!("%{escaped}%")
    }

    /// 新しい順に取り出す。`before_id` を渡すとそれより古い行から続きを返す。
    ///
    /// 絞り込みなしの [`HistoryStore::search`] と同じ。テストと内部利用向け。
    #[cfg(test)]
    pub fn recent(
        &self,
        limit: u32,
        before_id: Option<i64>,
    ) -> Result<Vec<SessionRow>, HistoryError> {
        self.search(limit, before_id, None)
    }

    /// 新しい順に取り出す。`query` を渡すと本文・挿入先を部分一致で絞る。
    ///
    /// **失敗時に空の `Vec` を返さない。** 読めなかったことと
    /// 0 件であることは、UI にとってまったく違う情報。
    ///
    /// 大文字小文字は SQLite の `LIKE` の既定 (ASCII は区別しない) に従う。
    pub fn search(
        &self,
        limit: u32,
        before_id: Option<i64>,
        query: Option<&str>,
    ) -> Result<Vec<SessionRow>, HistoryError> {
        let conn = self.connect()?;
        let limit = limit.clamp(1, 500) as i64;
        let pattern = query
            .map(str::trim)
            .filter(|q| !q.is_empty())
            .map(Self::like_pattern);

        let mut stmt = conn
            .prepare(
                "SELECT id, started_at_ms, duration_ms, target_process, target_hwnd,
                        raw_text, formatted_text, outcome, outcome_reason,
                        stt_ms, format_ms, inject_outcome, clipboard_state,
                        wav_path, created_at_ms, style_profile,
                        format_provider, format_skip_kind
                   FROM sessions
                  WHERE (?2 IS NULL OR id < ?2)
                    AND (?3 IS NULL
                         OR raw_text       LIKE ?3 ESCAPE '\\'
                         OR formatted_text LIKE ?3 ESCAPE '\\'
                         OR target_process LIKE ?3 ESCAPE '\\')
                  ORDER BY id DESC
                  LIMIT ?1",
            )
            .map_err(|e| HistoryError::Query(e.to_string()))?;

        let rows = stmt
            .query_map(params![limit, before_id, pattern], row_to_session)
            .map_err(|e| HistoryError::Query(e.to_string()))?
            .collect::<Result<Vec<_>, _>>()
            .map_err(|e| HistoryError::Query(e.to_string()))?;
        Ok(rows)
    }

    /// 未転写行 (退避 WAV を持つ行) をまとめて消す。
    ///
    /// ファイルも一緒に消す ([`HistoryStore`] の所有権ルール)。
    pub fn delete_untranscribed(&self) -> Result<Removal, HistoryError> {
        let conn = self.connect()?;
        // (id, wav_path) で拾う。**id を持ち回るのが要点** —
        // 条件式で消し直すと、その間にワーカーが登録した新しい失敗録音まで
        // 巻き込み、ファイルを残したまま行だけ消えて次回起動で復活する。
        let targets: Vec<(i64, String)> = {
            let mut stmt = conn
                .prepare(
                    "SELECT id, wav_path FROM sessions
                      WHERE wav_path IS NOT NULL AND outcome = ?1",
                )
                .map_err(|e| HistoryError::Query(e.to_string()))?;
            let rows = stmt
                .query_map(params![OUTCOME_UNTRANSCRIBED], |row| {
                    Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?))
                })
                .map_err(|e| HistoryError::Query(e.to_string()))?
                .collect::<Result<Vec<_>, _>>()
                .map_err(|e| HistoryError::Query(e.to_string()))?;
            rows
        };

        let mut removed = 0usize;
        let mut failures = Vec::new();
        let mut deletable: Vec<i64> = Vec::new();
        for (id, path) in targets {
            match remove_wav_files(&path) {
                Ok(()) => {
                    removed += 1;
                    deletable.push(id);
                }
                Err(e) => {
                    log::error!("退避 WAV を削除できません: {e}");
                    failures.push(path);
                }
            }
        }

        // ファイルを手放せた行だけを、id 指定で消す。
        let mut rows = 0u64;
        for id in deletable {
            rows += conn
                .execute("DELETE FROM sessions WHERE id = ?1", params![id])
                .map_err(|e| HistoryError::Query(e.to_string()))? as u64;
        }

        Ok(Removal {
            rows,
            wavs_removed: removed,
            wav_failures: failures,
        })
    }

    /// 未転写行の件数。
    pub fn untranscribed_count(&self) -> Result<u64, HistoryError> {
        let conn = self.connect()?;
        conn.query_row(
            "SELECT COUNT(*) FROM sessions WHERE outcome = ?1",
            params![OUTCOME_UNTRANSCRIBED],
            |row| row.get::<_, i64>(0),
        )
        .map(|v| v as u64)
        .map_err(|e| HistoryError::Query(e.to_string()))
    }

    /// 1 件取得。
    pub fn get(&self, id: i64) -> Result<Option<SessionRow>, HistoryError> {
        let conn = self.connect()?;
        conn.query_row(
            "SELECT id, started_at_ms, duration_ms, target_process, target_hwnd,
                    raw_text, formatted_text, outcome, outcome_reason,
                    stt_ms, format_ms, inject_outcome, clipboard_state,
                    wav_path, created_at_ms, style_profile,
                    format_provider, format_skip_kind
               FROM sessions WHERE id = ?1",
            params![id],
            row_to_session,
        )
        .optional()
        .map_err(|e| HistoryError::Query(e.to_string()))
    }

    /// 未転写行に紐づく WAV のパスを引く。
    pub fn wav_path(&self, id: i64) -> Result<Option<String>, HistoryError> {
        let conn = self.connect()?;
        conn.query_row(
            "SELECT wav_path FROM sessions WHERE id = ?1",
            params![id],
            |row| row.get::<_, Option<String>>(0),
        )
        .optional()
        .map(Option::flatten)
        .map_err(|e| HistoryError::Query(e.to_string()))
    }

    /// 総件数。
    pub fn count(&self) -> Result<u64, HistoryError> {
        let conn = self.connect()?;
        conn.query_row("SELECT COUNT(*) FROM sessions", [], |row| {
            row.get::<_, i64>(0)
        })
        .map(|v| v as u64)
        .map_err(|e| HistoryError::Query(e.to_string()))
    }

    /// 1 件削除。**その行が持っている WAV も消す。**
    ///
    /// ファイルを消せなかった場合は行も消さない。行を消してファイルを残すと、
    /// 次の起動で「知らないファイル」として取り込まれ、削除したはずの履歴が
    /// 復活する。
    pub fn delete(&self, id: i64) -> Result<Removal, HistoryError> {
        let mut removed = 0usize;
        let mut failures = Vec::new();
        if let Some(path) = self.wav_path(id)? {
            match remove_wav_files(&path) {
                Ok(()) => removed += 1,
                Err(e) => {
                    log::error!("退避 WAV を削除できません: {e}");
                    failures.push(path);
                }
            }
        }
        if !failures.is_empty() {
            // 所有ファイルを手放せていないので行は残す。
            return Ok(Removal {
                rows: 0,
                wavs_removed: removed,
                wav_failures: failures,
            });
        }

        let conn = self.connect()?;
        let rows = conn
            .execute("DELETE FROM sessions WHERE id = ?1", params![id])
            .map_err(|e| HistoryError::Query(e.to_string()))? as u64;
        Ok(Removal {
            rows,
            wavs_removed: removed,
            wav_failures: Vec::new(),
        })
    }

    /// 全消去。ユーザーの明示操作でのみ呼ぶこと。
    ///
    /// 退避 WAV も消す。残すと次の起動で復活し、「すべて削除」が嘘になる。
    /// 消せなかったファイルを持つ行だけは残し、その事実を返す。
    ///
    /// 消している間に取り込まれた録音は、一覧に残す。行だけを消すと、
    /// 残ったファイルが次の起動で「消したはずの履歴」として戻る。
    pub fn clear(&self) -> Result<Removal, HistoryError> {
        self.clear_rows(self.rows_with_audio()?)
    }

    /// 音声を持つ行の (id, パス)。
    fn rows_with_audio(&self) -> Result<Vec<(i64, String)>, HistoryError> {
        let conn = self.connect()?;
        let mut stmt = conn
            .prepare("SELECT id, wav_path FROM sessions WHERE wav_path IS NOT NULL")
            .map_err(|e| HistoryError::Query(e.to_string()))?;
        let rows = stmt
            .query_map([], |row| {
                Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?))
            })
            .map_err(|e| HistoryError::Query(e.to_string()))?
            .collect::<Result<Vec<_>, _>>()
            .map_err(|e| HistoryError::Query(e.to_string()))?;
        Ok(rows)
    }

    /// 音声の無い行の全部と、`owned` のうちファイルを消せた行を消す。
    ///
    /// 音声を持つ行は **id で消す**。条件で消すと、`owned` を作った後に
    /// ワーカーが載せた行まで、ファイルを残したまま消してしまう。
    fn clear_rows(&self, owned: Vec<(i64, String)>) -> Result<Removal, HistoryError> {
        let conn = self.connect()?;
        let mut removed = 0usize;
        let mut failures = Vec::new();
        let mut rows = 0u64;
        for (id, path) in owned {
            match remove_wav_files(&path) {
                Ok(()) => {
                    removed += 1;
                    rows += conn
                        .execute("DELETE FROM sessions WHERE id = ?1", params![id])
                        .map_err(|e| HistoryError::Query(e.to_string()))?
                        as u64;
                }
                Err(e) => {
                    log::error!("退避 WAV を削除できません: {e}");
                    failures.push(path);
                }
            }
        }
        rows += conn
            .execute("DELETE FROM sessions WHERE wav_path IS NULL", [])
            .map_err(|e| HistoryError::Query(e.to_string()))? as u64;

        Ok(Removal {
            rows,
            wavs_removed: removed,
            wav_failures: failures,
        })
    }

    /// 保持期限を過ぎた行を消す。`days == 0` なら無制限 (何もしない)。
    ///
    /// **WAV を持っている行は消さない。**
    ///
    /// 消してしまうと、起動のたびに「取り込む → 期限切れで消す」を
    /// 際限なく繰り返し、WAV はディスクに残り続けるのに履歴には
    /// 一度も現れない、という状態になる (実機の起動テストで発見)。
    /// 未転写行は「まだ回収できていないデータ」であって、
    /// 保持ポリシーが捨ててよい過去の記録ではない。
    ///
    /// 判定を `outcome` ではなく `wav_path` で行うのが要点。再転写に成功した
    /// 行は outcome が変わるが、ファイルを手放せていなければまだ持ち主であり、
    /// ここで消すと同じループの一段上を再現してしまう
    /// (回収したテキストが期限で消え、幽霊の未転写行が残る)。
    pub fn purge_older_than(&self, days: u32) -> Result<u64, HistoryError> {
        if days == 0 {
            return Ok(0);
        }
        let cutoff = cutoff_ms(now_ms(), days);
        let conn = self.connect()?;
        conn.execute(
            "DELETE FROM sessions WHERE started_at_ms < ?1 AND wav_path IS NULL",
            params![cutoff as i64],
        )
        .map(|n| n as u64)
        .map_err(|e| HistoryError::Query(e.to_string()))
    }

    /// 挿入先ごとの録音件数を多い順に数える。
    ///
    /// 「よく喋っているのに文体プロファイルが無いアプリ」を設定画面へ
    /// 出すための材料。**ここでは絞り込まない** — どのプロファイルに
    /// 覆われているかの判定は [`crate::style::suggest_uncovered`] に
    /// 一本化してある (同じ判定を 2 か所に書かないため)。
    ///
    /// 未転写行 (STT が通っていない) も数える。喋った回数という意味では
    /// 同じで、除くと「失敗が多いアプリほど提案されない」ことになる。
    ///
    /// 大文字小文字は畳む。`Slack.exe` と `slack.exe` が別アプリとして
    /// 並ぶと、上位が同じアプリの表記ゆれで埋まる。
    pub fn process_usage(&self, limit: u32) -> Result<Vec<crate::style::ProcessUsage>, HistoryError> {
        let conn = self.connect()?;
        let limit = limit.clamp(1, 100) as i64;
        let mut stmt = conn
            .prepare(
                "SELECT LOWER(target_process) AS name, COUNT(*) AS n
                   FROM sessions
                  WHERE TRIM(target_process) <> ''
                  GROUP BY name
                  ORDER BY n DESC, name ASC
                  LIMIT ?1",
            )
            .map_err(|e| HistoryError::Query(e.to_string()))?;
        let rows = stmt
            .query_map(params![limit], |row| {
                Ok(crate::style::ProcessUsage {
                    process: row.get(0)?,
                    sessions: row.get::<_, i64>(1)? as u64,
                })
            })
            .map_err(|e| HistoryError::Query(e.to_string()))?
            .collect::<Result<Vec<_>, _>>()
            .map_err(|e| HistoryError::Query(e.to_string()))?;
        Ok(rows)
    }

    /// ダッシュボード用の集計統計を取得する。
    ///
    /// `typing_speed_chars_per_min` は文字/分。節約時間の計算に使う。
    /// 文字数 = LENGTH(COALESCE(formatted_text, raw_text, ''))
    /// 節約時間 (ms) = total_chars / typing_speed_chars_per_min * 60000 - total_recording_time_ms
    pub fn get_dashboard_stats(
        &self,
        typing_speed_chars_per_min: u32,
    ) -> Result<DashboardStats, HistoryError> {
        let conn = self.connect()?;

        // 全期間の集計
        let (total_chars, total_sessions, total_recording_time_ms): (u64, u64, u64) = conn
            .query_row(
                "SELECT
                    COALESCE(SUM(LENGTH(COALESCE(formatted_text, raw_text, ''))), 0),
                    COUNT(*),
                    COALESCE(SUM(duration_ms), 0)
                 FROM sessions",
                [],
                |row| {
                    Ok((
                        row.get::<_, i64>(0)? as u64,
                        row.get::<_, i64>(1)? as u64,
                        row.get::<_, i64>(2)? as u64,
                    ))
                },
            )
            .map_err(|e| HistoryError::Query(e.to_string()))?;

        // 節約時間の計算 (ms)
        // total_chars / typing_speed_chars_per_min * 60000 - total_recording_time_ms
        let time_saved_ms = if typing_speed_chars_per_min > 0 {
            let typing_time_ms =
                (total_chars as f64 / typing_speed_chars_per_min as f64 * 60000.0) as i64;
            typing_time_ms - total_recording_time_ms as i64
        } else {
            0
        };

        // 日次集計 (新しい順)
        let mut stmt = conn
            .prepare(
                "SELECT
                    date(started_at_ms / 1000, 'unixepoch') as day,
                    COALESCE(SUM(LENGTH(COALESCE(formatted_text, raw_text, ''))), 0),
                    COUNT(*),
                    COALESCE(SUM(duration_ms), 0)
                 FROM sessions
                 GROUP BY day
                 ORDER BY day DESC",
            )
            .map_err(|e| HistoryError::Query(e.to_string()))?;

        let daily_stats = stmt
            .query_map([], |row| {
                Ok(DailyStat {
                    date: row.get(0)?,
                    chars: row.get::<_, i64>(1)? as u64,
                    sessions: row.get::<_, i64>(2)? as u64,
                    recording_time_ms: row.get::<_, i64>(3)? as u64,
                })
            })
            .map_err(|e| HistoryError::Query(e.to_string()))?
            .collect::<Result<Vec<_>, _>>()
            .map_err(|e| HistoryError::Query(e.to_string()))?;

        Ok(DashboardStats {
            total_chars,
            total_sessions,
            total_recording_time_ms,
            time_saved_ms,
            daily_stats,
        })
    }
}

/// 削除の結果。行とファイルの両方について報告する。
///
/// 「行は消えたがファイルは残った」を無言にしないための型。
#[derive(Debug, Clone, Default, Serialize, PartialEq, Eq)]
pub struct Removal {
    /// 削除できた行数。
    pub rows: u64,
    /// 削除できた WAV の数。
    pub wavs_removed: usize,
    /// 削除できなかった WAV のパス (該当行は残してある)。
    pub wav_failures: Vec<String>,
}

impl Removal {
    /// 消し残しがあるか。
    pub fn is_complete(&self) -> bool {
        self.wav_failures.is_empty()
    }
}

/// 退避 WAV とその隣のメタ JSON を消す。
///
/// 既に無い場合は成功扱い (目的は「残っていないこと」なので)。
fn remove_wav_files(wav_path: &str) -> Result<(), String> {
    let wav = std::path::Path::new(wav_path);
    remove_if_exists(wav)?;
    // メタが消せなくても致命ではないが、残すと退避先が散らかる。
    let meta = wav.with_extension("json");
    if let Err(e) = remove_if_exists(&meta) {
        log::warn!("退避メタ情報を削除できません ({}): {e}", meta.display());
    }
    Ok(())
}

fn remove_if_exists(path: &std::path::Path) -> Result<(), String> {
    match std::fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(format!("{}: {e}", path.display())),
    }
}

/// 保持期限の境界時刻 (これより古い行は消す)。純関数なのでテストできる。
fn cutoff_ms(now_ms: u64, days: u32) -> u64 {
    let span = (days as u64).saturating_mul(24 * 60 * 60 * 1_000);
    now_ms.saturating_sub(span)
}

fn row_to_session(row: &rusqlite::Row<'_>) -> rusqlite::Result<SessionRow> {
    let wav_path: Option<String> = row.get(13)?;
    Ok(SessionRow {
        id: row.get(0)?,
        started_at_ms: row.get::<_, i64>(1)? as u64,
        duration_ms: row.get::<_, i64>(2)? as u64,
        target_process: row.get(3)?,
        target_hwnd: row.get(4)?,
        raw_text: row.get(5)?,
        formatted_text: row.get(6)?,
        outcome: row.get(7)?,
        outcome_reason: row.get(8)?,
        stt_ms: row.get::<_, Option<i64>>(9)?.map(|v| v as u64),
        format_ms: row.get::<_, Option<i64>>(10)?.map(|v| v as u64),
        inject_outcome: row.get(11)?,
        clipboard_state: row.get(12)?,
        has_audio: wav_path.is_some(),
        created_at_ms: row.get::<_, i64>(14)? as u64,
        style_profile: row.get(15)?,
        format_provider: row.get(16)?,
        format_skip_kind: row.get(17)?,
    })
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

fn schema_version(conn: &Connection) -> Result<i64, HistoryError> {
    conn.query_row("PRAGMA user_version", [], |row| row.get(0))
        .map_err(|e| HistoryError::Open(e.to_string()))
}

/// `PRAGMA user_version` 方式のマイグレーション。
///
/// 版を 1 つずつ上げる形にしてあるので、将来 v4 を足すときは
/// `if version < 4 { ... }` を追記するだけでよい。既存の DB は
/// 自分の版から順に適用される。**版を下げる移行は用意しない**
/// (古いアプリで新しい DB を開く運用を想定しない)。
///
/// # 全部を 1 つのトランザクションで行う
///
/// 列だけ足して版を上げる前に止まると、次に「列が既にある」で失敗し続ける。
/// 途中で失敗したら丸ごと戻し、次の接続でやり直せるようにする。
/// 版はロックを取ってから読む。画面とワーカーが同時に開いても、
/// 後の方は移行済みの版を見て何もしない。
fn migrate(conn: &Connection) -> Result<(), HistoryError> {
    let failed = |e: rusqlite::Error| HistoryError::Migrate(e.to_string());
    let tx = Transaction::new_unchecked(conn, TransactionBehavior::Immediate).map_err(failed)?;
    let version = schema_version(&tx)?;
    if version >= SCHEMA_VERSION {
        return Ok(());
    }

    if version < 1 {
        tx.execute_batch(
            "CREATE TABLE IF NOT EXISTS sessions (
                 id              INTEGER PRIMARY KEY AUTOINCREMENT,
                 started_at_ms   INTEGER NOT NULL,
                 duration_ms     INTEGER NOT NULL,
                 target_process  TEXT    NOT NULL,
                 target_hwnd     INTEGER NOT NULL,
                 raw_text        TEXT,
                 formatted_text  TEXT,
                 outcome         TEXT    NOT NULL,
                 outcome_reason  TEXT,
                 stt_ms          INTEGER,
                 format_ms       INTEGER,
                 inject_outcome  TEXT,
                 clipboard_state TEXT,
                 wav_path        TEXT,
                 created_at_ms   INTEGER NOT NULL
             );
             CREATE INDEX IF NOT EXISTS idx_sessions_started_at
                 ON sessions(started_at_ms DESC);
             -- 失敗 WAV の取り込みを冪等にする。
             CREATE UNIQUE INDEX IF NOT EXISTS idx_sessions_wav_path
                 ON sessions(wav_path) WHERE wav_path IS NOT NULL;",
        )
        .map_err(failed)?;
    }

    if version < 2 {
        // 版 1 で作られた既存 DB に列を足す。**作り直さない** —
        // ここに入っているのは利用者の発話そのもので、失えば戻らない。
        // 既存行の値は NULL のまま = 「記録していない」を表す
        // (`SessionDraft::style_profile` の doc)。
        add_text_column(&tx, "style_profile").map_err(failed)?;
    }

    if version < 3 {
        // どの提供元が整形したかと、主を採らなかった理由の種類。
        // 既存行は NULL のまま = 「記録していない」
        // (`SessionDraft::format_provider` の doc)。
        add_text_column(&tx, "format_provider").map_err(failed)?;
        add_text_column(&tx, "format_skip_kind").map_err(failed)?;
    }

    tx.pragma_update(None, "user_version", SCHEMA_VERSION)
        .map_err(failed)?;
    tx.commit().map_err(failed)?;
    log::info!("履歴データベースを版 {SCHEMA_VERSION} へ初期化しました");
    Ok(())
}

/// `sessions` に TEXT の列を足す。既にあれば何もしない。
///
/// 0.9.0 までは、版 2 への移行が列の追加と版の更新を別々に確定していた。
/// その間で止まった DB は、版は古いのに列だけある。
fn add_text_column(conn: &Connection, name: &str) -> rusqlite::Result<()> {
    let exists: bool = conn.query_row(
        "SELECT EXISTS (SELECT 1 FROM pragma_table_info('sessions') WHERE name = ?1)",
        params![name],
        |row| row.get(0),
    )?;
    if !exists {
        conn.execute_batch(&format!("ALTER TABLE sessions ADD COLUMN {name} TEXT"))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    struct TempDb {
        dir: PathBuf,
        store: HistoryStore,
    }

    impl TempDb {
        fn new(tag: &str) -> Self {
            let dir = std::env::temp_dir().join(format!(
                "nox-history-{tag}-{}-{:?}",
                std::process::id(),
                std::thread::current().id()
            ));
            let _ = std::fs::remove_dir_all(&dir);
            let store = HistoryStore::new(dir.join("nox-voice.db"));
            store.initialize().expect("初期化できる");
            Self { dir, store }
        }
    }

    impl Drop for TempDb {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    fn draft(started_at_ms: u64) -> SessionDraft {
        SessionDraft {
            started_at_ms,
            duration_ms: 2_500,
            target_process: "notepad.exe".to_string(),
            target_hwnd: 0x1234,
            raw_text: Some("えーと こんにちは".to_string()),
            formatted_text: Some("こんにちは。".to_string()),
            outcome: OUTCOME_FORMATTED.to_string(),
            outcome_reason: None,
            stt_ms: Some(800),
            format_ms: Some(1_200),
            wav_path: None,
            style_profile: Some("chat.slack".to_string()),
            format_provider: None,
            format_skip_kind: None,
        }
    }

    // --- スキーマ往復 ---

    #[test]
    fn inserted_row_round_trips_every_field() {
        let db = TempDb::new("roundtrip");
        let id = db.store.insert(&draft(1_700_000_000_000)).expect("書ける");

        let row = db.store.get(id).expect("読める").expect("行がある");
        assert_eq!(row.id, id);
        assert_eq!(row.started_at_ms, 1_700_000_000_000);
        assert_eq!(row.duration_ms, 2_500);
        assert_eq!(row.target_process, "notepad.exe");
        assert_eq!(row.target_hwnd, 0x1234);
        assert_eq!(row.raw_text.as_deref(), Some("えーと こんにちは"));
        assert_eq!(row.formatted_text.as_deref(), Some("こんにちは。"));
        assert_eq!(row.outcome, OUTCOME_FORMATTED);
        assert_eq!(row.stt_ms, Some(800));
        assert_eq!(row.format_ms, Some(1_200));
        // 注入はまだ行われていない。
        assert_eq!(row.inject_outcome, None);
        assert_eq!(row.clipboard_state, None);
        assert!(!row.has_audio);
        assert!(row.created_at_ms > 0);
    }

    #[test]
    fn raw_transcript_survives_even_when_formatting_degraded() {
        // R5: 生転写と整形結果を並置できることが履歴の存在意義。
        let db = TempDb::new("degraded");
        let mut d = draft(1_700_000_000_000);
        d.outcome = OUTCOME_RAW_FALLBACK.to_string();
        d.outcome_reason = Some("Gemini のレート制限に達しました".to_string());
        d.formatted_text = d.raw_text.clone();
        let id = db.store.insert(&d).expect("書ける");

        let row = db.store.get(id).expect("読める").expect("行がある");
        assert_eq!(row.outcome, OUTCOME_RAW_FALLBACK);
        assert_eq!(
            row.outcome_reason.as_deref(),
            Some("Gemini のレート制限に達しました")
        );
        assert_eq!(row.raw_text, row.formatted_text);
    }

    #[test]
    fn injection_result_is_written_after_the_row_exists() {
        // R4: 行は注入前に作られ、結果だけ後から足される。
        let db = TempDb::new("inject-update");
        let id = db.store.insert(&draft(1_700_000_000_000)).expect("書ける");
        db.store
            .update_injection(id, "injected", "restored_original")
            .expect("更新できる");

        let row = db.store.get(id).expect("読める").expect("行がある");
        assert_eq!(row.inject_outcome.as_deref(), Some("injected"));
        assert_eq!(row.clipboard_state.as_deref(), Some("restored_original"));
        // 本文は壊れていない。
        assert_eq!(row.raw_text.as_deref(), Some("えーと こんにちは"));
    }

    #[test]
    fn text_prefers_formatted_but_falls_back_to_raw() {
        let mut row = SessionRow {
            id: 1,
            started_at_ms: 0,
            duration_ms: 0,
            target_process: String::new(),
            target_hwnd: 0,
            raw_text: Some("生".to_string()),
            formatted_text: Some("整形".to_string()),
            outcome: OUTCOME_FORMATTED.to_string(),
            outcome_reason: None,
            stt_ms: None,
            format_ms: None,
            inject_outcome: None,
            clipboard_state: None,
            has_audio: false,
            created_at_ms: 0,
            style_profile: None,
            format_provider: None,
            format_skip_kind: None,
        };
        assert_eq!(row.text(), Some("整形"));
        row.formatted_text = None;
        assert_eq!(row.text(), Some("生"));
        // 空文字の整形結果で生転写を隠さない。
        row.formatted_text = Some(String::new());
        assert_eq!(row.text(), Some("生"));
        row.raw_text = None;
        row.formatted_text = None;
        assert_eq!(row.text(), None);
    }

    // --- 一覧とページング ---

    #[test]
    fn recent_returns_newest_first_and_pages() {
        let db = TempDb::new("paging");
        let mut ids = Vec::new();
        for i in 0..5 {
            ids.push(
                db.store
                    .insert(&draft(1_700_000_000_000 + i))
                    .expect("書ける"),
            );
        }

        let page1 = db.store.recent(3, None).expect("読める");
        assert_eq!(page1.len(), 3);
        assert_eq!(page1[0].id, ids[4], "新しい順になっていない");
        assert_eq!(page1[2].id, ids[2]);

        let page2 = db.store.recent(3, Some(page1[2].id)).expect("読める");
        assert_eq!(page2.len(), 2, "続きが取れていない");
        assert_eq!(page2[0].id, ids[1]);
        assert_eq!(page2[1].id, ids[0]);

        // 末尾より先は空 (エラーではない)。
        assert!(db.store.recent(3, Some(ids[0])).expect("読める").is_empty());
    }

    #[test]
    fn empty_history_is_ok_not_an_error() {
        // 「0 件」と「読めなかった」は別物。0 件は Ok(空) で表す。
        let db = TempDb::new("empty");
        assert!(db.store.recent(50, None).expect("読める").is_empty());
        assert_eq!(db.store.count().expect("読める"), 0);
    }

    #[test]
    fn unreadable_database_is_an_error_not_an_empty_list() {
        // 読めない状態を空に化けさせない (空と取り違えると、上書きで台帳が静かに壊れる)。
        let dir = std::env::temp_dir().join(format!("nox-history-broken-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("テスト用ディレクトリ");
        let path = dir.join("nox-voice.db");
        std::fs::write(&path, b"this is definitely not a sqlite file").expect("書ける");

        let store = HistoryStore::new(path);
        let result = store.recent(50, None);
        assert!(
            result.is_err(),
            "壊れた DB から空リストを返した (UI が『履歴 0 件』と表示してしまう)"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    // --- 失敗 WAV の取り込み ---

    #[test]
    fn untranscribed_rows_are_imported_once() {
        let db = TempDb::new("untranscribed");
        let mut d = draft(1_700_000_000_000);
        d.raw_text = None;
        d.formatted_text = None;
        d.outcome = OUTCOME_UNTRANSCRIBED.to_string();
        d.stt_ms = None;
        d.format_ms = None;
        d.wav_path = Some(r"C:\tmp\failed\1700000000000.wav".to_string());

        let first = db.store.insert_untranscribed(&d).expect("書ける");
        assert!(first.is_some());

        // 起動のたびに走っても増えない。
        let second = db.store.insert_untranscribed(&d).expect("書ける");
        assert_eq!(second, None, "同じ WAV が二重登録された");
        assert_eq!(db.store.count().expect("読める"), 1);

        let row = db
            .store
            .get(first.expect("id"))
            .expect("読める")
            .expect("行");
        assert!(row.has_audio, "再転写できる行として見えていない");
        assert_eq!(row.outcome, OUTCOME_UNTRANSCRIBED);
        assert_eq!(row.raw_text, None);
    }

    #[test]
    fn untranscribed_without_a_wav_path_is_rejected() {
        let db = TempDb::new("untranscribed-nopath");
        let d = draft(1_700_000_000_000);
        assert!(db.store.insert_untranscribed(&d).is_err());
    }

    #[test]
    fn retranscription_fills_in_the_row() {
        let db = TempDb::new("retranscribe");
        let mut d = draft(1_700_000_000_000);
        d.raw_text = None;
        d.formatted_text = None;
        d.outcome = OUTCOME_UNTRANSCRIBED.to_string();
        d.wav_path = Some(r"C:\tmp\failed\a.wav".to_string());
        let id = db
            .store
            .insert_untranscribed(&d)
            .expect("書ける")
            .expect("id");

        db.store
            .update_transcription(
                id,
                &TranscriptionUpdate {
                    raw_text: "生転写",
                    formatted_text: "整形後。",
                    outcome: OUTCOME_FORMATTED,
                    outcome_reason: None,
                    stt_ms: 700,
                    format_ms: 900,
                    format_provider: None,
                    format_skip_kind: None,
                },
            )
            .expect("更新できる");

        let row = db.store.get(id).expect("読める").expect("行");
        assert_eq!(row.raw_text.as_deref(), Some("生転写"));
        assert_eq!(row.formatted_text.as_deref(), Some("整形後。"));
        assert_eq!(row.outcome, OUTCOME_FORMATTED);
        assert_eq!(row.stt_ms, Some(700));
        // 実ファイルが無いパスなので「削除済み」とみなして所有権を手放す。
        // 回収済みの行は通常の録音と同じ状態 (音声なし) に収束する。
        assert!(!row.has_audio, "wav_path を持ったままだと幽霊行の元になる");
        assert_eq!(db.store.wav_path(id).expect("読める"), None);
    }

    // --- 検索 ---

    #[test]
    fn search_matches_body_and_target() {
        let db = TempDb::new("search");
        let mut a = draft(1);
        a.raw_text = Some("会議の議事録です".to_string());
        a.formatted_text = Some("会議の議事録です。".to_string());
        a.target_process = "slack.exe".to_string();
        let id_a = db.store.insert(&a).expect("書ける");

        let mut b = draft(2);
        b.raw_text = Some("買い物のメモ".to_string());
        b.formatted_text = Some("買い物のメモ。".to_string());
        b.target_process = "notepad.exe".to_string();
        let id_b = db.store.insert(&b).expect("書ける");

        let hits = db.store.search(50, None, Some("議事録")).expect("読める");
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].id, id_a);

        // 挿入先アプリ名でも引ける。
        let hits = db.store.search(50, None, Some("notepad")).expect("読める");
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].id, id_b);

        // 空・空白は絞り込みなし。
        assert_eq!(
            db.store.search(50, None, Some("  ")).expect("読める").len(),
            2
        );
        assert_eq!(db.store.search(50, None, None).expect("読める").len(), 2);
    }

    #[test]
    fn search_is_case_insensitive_for_ascii() {
        let db = TempDb::new("search-case");
        let mut d = draft(1);
        d.target_process = "Slack.exe".to_string();
        db.store.insert(&d).expect("書ける");
        assert_eq!(
            db.store
                .search(50, None, Some("slack"))
                .expect("読める")
                .len(),
            1
        );
        assert_eq!(
            db.store
                .search(50, None, Some("SLACK"))
                .expect("読める")
                .len(),
            1
        );
    }

    #[test]
    fn wildcards_in_the_query_are_literal() {
        // `%` を打った人は「%」を含む発話を探している。全件返してはいけない。
        let db = TempDb::new("search-escape");
        let mut with = draft(1);
        with.formatted_text = Some("達成率は50%でした。".to_string());
        let id = db.store.insert(&with).expect("書ける");
        let mut without = draft(2);
        without.formatted_text = Some("達成率は半分でした。".to_string());
        db.store.insert(&without).expect("書ける");

        let hits = db.store.search(50, None, Some("50%")).expect("読める");
        assert_eq!(hits.len(), 1, "ワイルドカード扱いで全件返った");
        assert_eq!(hits[0].id, id);

        // `_` も同様 (1 文字ワイルドカードにしない)。
        let hits = db.store.search(50, None, Some("5_%")).expect("読める");
        assert!(
            hits.is_empty(),
            "アンダースコアが 1 文字ワイルドカードになっている"
        );
    }

    #[test]
    fn like_pattern_escapes_the_special_characters() {
        assert_eq!(HistoryStore::like_pattern("abc"), "%abc%");
        assert_eq!(HistoryStore::like_pattern("50%"), "%50\\%%");
        assert_eq!(HistoryStore::like_pattern("a_b"), "%a\\_b%");
        // エスケープ文字自身も退避する。
        assert_eq!(HistoryStore::like_pattern("a\\b"), "%a\\\\b%");
    }

    #[test]
    fn search_pages_like_recent_does() {
        let db = TempDb::new("search-page");
        let mut ids = Vec::new();
        for i in 0..5 {
            let mut d = draft(i);
            d.formatted_text = Some(format!("共通語 {i}"));
            ids.push(db.store.insert(&d).expect("書ける"));
        }
        let page1 = db.store.search(3, None, Some("共通語")).expect("読める");
        assert_eq!(page1.len(), 3);
        let page2 = db
            .store
            .search(3, Some(page1[2].id), Some("共通語"))
            .expect("読める");
        assert_eq!(page2.len(), 2);
        assert_eq!(page2[1].id, ids[0]);
    }

    // --- 未転写のまとめ削除 ---

    #[test]
    fn deleting_untranscribed_rows_removes_their_audio_only() {
        let db = TempDb::new("delete-untranscribed");
        let (pending_id, wav) = seed_pending(&db, "pending");
        let kept_id = db.store.insert(&draft(now_ms())).expect("書ける");

        assert_eq!(db.store.untranscribed_count().expect("読める"), 1);
        let removal = db.store.delete_untranscribed().expect("消せる");
        assert_eq!(removal.rows, 1);
        assert_eq!(removal.wavs_removed, 1);
        assert!(!wav.exists(), "WAV が残っている");
        assert!(db.store.get(pending_id).expect("読める").is_none());
        assert!(
            db.store.get(kept_id).expect("読める").is_some(),
            "転写済みの行まで消した"
        );
        assert_eq!(db.store.untranscribed_count().expect("読める"), 0);
    }

    #[test]
    fn deleting_untranscribed_when_there_are_none_is_a_no_op() {
        let db = TempDb::new("delete-untranscribed-empty");
        db.store.insert(&draft(now_ms())).expect("書ける");
        let removal = db.store.delete_untranscribed().expect("消せる");
        assert_eq!(removal.rows, 0);
        assert!(removal.is_complete());
        assert_eq!(db.store.count().expect("読める"), 1);
    }

    // --- 削除と保持ポリシー ---

    #[test]
    fn delete_removes_only_the_requested_row() {
        let db = TempDb::new("delete");
        let a = db.store.insert(&draft(1)).expect("書ける");
        let b = db.store.insert(&draft(2)).expect("書ける");

        assert_eq!(db.store.delete(a).expect("消せる").rows, 1);
        assert!(db.store.get(a).expect("読める").is_none());
        assert!(db.store.get(b).expect("読める").is_some());

        // 存在しない ID の削除は 0 件 (エラーではない)。
        assert_eq!(db.store.delete(a).expect("消せる").rows, 0);
    }

    #[test]
    fn clear_removes_everything_and_reports_the_count() {
        let db = TempDb::new("clear");
        for i in 0..3 {
            db.store.insert(&draft(i)).expect("書ける");
        }
        let removal = db.store.clear().expect("消せる");
        assert_eq!(removal.rows, 3);
        assert!(removal.is_complete());
        assert_eq!(db.store.count().expect("読める"), 0);
    }

    #[test]
    fn retention_deletes_only_expired_rows() {
        let db = TempDb::new("retention");
        let now = now_ms();
        let day = 24 * 60 * 60 * 1_000u64;
        let old = db.store.insert(&draft(now - 40 * day)).expect("書ける");
        let fresh = db.store.insert(&draft(now - 3 * day)).expect("書ける");

        let purged = db.store.purge_older_than(30).expect("消せる");
        assert_eq!(purged, 1);
        assert!(db.store.get(old).expect("読める").is_none());
        assert!(db.store.get(fresh).expect("読める").is_some());
    }

    /// 未転写行は保持期限で消さない。
    ///
    /// 消すと「起動のたびに取り込んでは消える」無限ループになり、
    /// 退避した音声が履歴に一度も現れないまま残り続ける。
    #[test]
    fn retention_keeps_untranscribed_rows_with_audio() {
        let db = TempDb::new("retention-untranscribed");
        let now = now_ms();
        let day = 24 * 60 * 60 * 1_000u64;

        // 保持期限をとうに過ぎた失敗録音 (退避 WAV あり)。
        let mut pending = draft(now - 400 * day);
        pending.raw_text = None;
        pending.formatted_text = None;
        pending.outcome = OUTCOME_UNTRANSCRIBED.to_string();
        pending.wav_path = Some(r"C:\tmp\failed\old.wav".to_string());
        let pending_id = db
            .store
            .insert_untranscribed(&pending)
            .expect("書ける")
            .expect("id");

        // 同じくらい古い、転写済みの行。
        let old_id = db.store.insert(&draft(now - 400 * day)).expect("書ける");

        let purged = db.store.purge_older_than(30).expect("消せる");
        assert_eq!(purged, 1, "転写済みの古い行だけが消えるはず");
        assert!(
            db.store.get(pending_id).expect("読める").is_some(),
            "未転写行が消された (次回起動で再取り込み → また削除、の無限ループになる)"
        );
        assert!(db.store.get(old_id).expect("読める").is_none());
    }

    /// 再転写に成功した行は、以後は通常どおり期限の対象になる。
    #[test]
    fn retention_applies_once_a_pending_row_is_transcribed() {
        let db = TempDb::new("retention-after-retranscribe");
        let now = now_ms();
        let day = 24 * 60 * 60 * 1_000u64;

        let mut pending = draft(now - 400 * day);
        pending.raw_text = None;
        pending.formatted_text = None;
        pending.outcome = OUTCOME_UNTRANSCRIBED.to_string();
        pending.wav_path = Some(r"C:\tmp\failed\pending-b.wav".to_string());
        let id = db
            .store
            .insert_untranscribed(&pending)
            .expect("書ける")
            .expect("id");

        db.store
            .update_transcription(
                id,
                &TranscriptionUpdate {
                    raw_text: "生転写",
                    formatted_text: "整形後。",
                    outcome: OUTCOME_FORMATTED,
                    outcome_reason: None,
                    stt_ms: 1,
                    format_ms: 1,
                    format_provider: None,
                    format_skip_kind: None,
                },
            )
            .expect("更新できる");

        assert_eq!(db.store.purge_older_than(30).expect("消せる"), 1);
        assert!(db.store.get(id).expect("読める").is_none());
    }

    #[test]
    fn retention_zero_means_keep_forever() {
        let db = TempDb::new("retention-zero");
        db.store.insert(&draft(0)).expect("書ける"); // epoch = 極めて古い
        assert_eq!(db.store.purge_older_than(0).expect("消せる"), 0);
        assert_eq!(db.store.count().expect("読める"), 1);
    }

    #[test]
    fn cutoff_is_computed_without_overflow() {
        let day = 24 * 60 * 60 * 1_000u64;
        assert_eq!(cutoff_ms(100 * day, 30), 70 * day);
        // 現在時刻が保持期間より小さくても panic しない。
        assert_eq!(cutoff_ms(day, 30), 0);
        assert_eq!(
            cutoff_ms(u64::MAX, u32::MAX),
            u64::MAX - (u32::MAX as u64) * day
        );
    }

    // --- WAV と DB 行のライフサイクル (レビュー指摘 M-1 / M-2) ---

    /// 実ファイルを持つ未転写行を作る。
    fn seed_pending(db: &TempDb, name: &str) -> (i64, PathBuf) {
        let wav_dir = db.dir.join("failed");
        std::fs::create_dir_all(&wav_dir).expect("作れる");
        let wav = wav_dir.join(format!("{name}.wav"));
        std::fs::write(&wav, b"RIFF____WAVEfmt ").expect("書ける");
        std::fs::write(wav.with_extension("json"), r#"{"error":"テスト"}"#).expect("書ける");

        let mut d = draft(now_ms());
        d.raw_text = None;
        d.formatted_text = None;
        d.outcome = OUTCOME_UNTRANSCRIBED.to_string();
        d.stt_ms = None;
        d.format_ms = None;
        d.wav_path = Some(wav.to_string_lossy().to_string());
        let id = db
            .store
            .insert_untranscribed(&d)
            .expect("書ける")
            .expect("id");
        (id, wav)
    }

    /// M-1 回帰: 削除した履歴は次回起動の取り込みで復活しない。
    ///
    /// 行だけ消して WAV を残すと、取り込みの重複判定 (wav_path の有無) も
    /// 一緒に消えるため、起動のたびに「削除したはずの履歴」が戻ってくる。
    #[test]
    fn deleting_a_row_also_removes_its_audio() {
        let db = TempDb::new("delete-wav");
        let (id, wav) = seed_pending(&db, "gone");
        assert!(wav.exists());

        let removal = db.store.delete(id).expect("消せる");
        assert_eq!(removal.rows, 1);
        assert_eq!(removal.wavs_removed, 1);
        assert!(removal.is_complete());

        assert!(!wav.exists(), "WAV が残っている (次回起動で復活する)");
        assert!(
            !wav.with_extension("json").exists(),
            "メタ JSON が残っている"
        );
        assert!(db.store.get(id).expect("読める").is_none());
    }

    /// M-1 回帰: 全消去も WAV ごと消す (でないと「すべて削除」が嘘になる)。
    #[test]
    fn clearing_history_also_removes_all_audio() {
        let db = TempDb::new("clear-wav");
        let (_, wav_a) = seed_pending(&db, "a");
        let (_, wav_b) = seed_pending(&db, "b");
        db.store.insert(&draft(now_ms())).expect("書ける"); // 音声なしの行

        let removal = db.store.clear().expect("消せる");
        assert_eq!(removal.rows, 3);
        assert_eq!(removal.wavs_removed, 2);
        assert!(removal.is_complete());
        assert!(!wav_a.exists() && !wav_b.exists(), "退避 WAV が残っている");
        assert_eq!(db.store.count().expect("読める"), 0);
    }

    /// 消せなかったファイルがあるときは、その行を残して報告する。
    ///
    /// 行だけ消してファイルを残すと復活するので、あえて残す方が正しい。
    #[test]
    fn a_row_survives_when_its_audio_cannot_be_removed() {
        let db = TempDb::new("delete-locked");
        let (id, wav) = seed_pending(&db, "locked");
        // ファイルを開いたままにして削除を失敗させる。
        let handle = std::fs::File::open(&wav).expect("開ける");

        let removal = db.store.delete(id).expect("エラーにはしない");
        if removal.is_complete() {
            // この環境では開いたままでも消せた。invariant は保たれている。
            assert!(!wav.exists());
            assert!(db.store.get(id).expect("読める").is_none());
        } else {
            assert_eq!(removal.rows, 0, "ファイルを残したまま行を消した");
            assert_eq!(removal.wav_failures.len(), 1);
            assert!(
                db.store.get(id).expect("読める").is_some(),
                "行が消えてファイルだけ残った (次回起動で復活する)"
            );
        }
        drop(handle);
    }

    /// M-2 回帰: 再転写に成功したら WAV を手放し、通常の行に収束する。
    ///
    /// `wav_path` を残したままだと、保持期限で行が消えた後にファイルが
    /// 再び未転写として取り込まれ、回収したテキストが失われる。
    #[test]
    fn a_successful_retranscription_releases_the_audio() {
        let db = TempDb::new("retranscribe-release");
        let (id, wav) = seed_pending(&db, "recovered");

        let updated = db
            .store
            .update_transcription(
                id,
                &TranscriptionUpdate {
                    raw_text: "回収した生転写",
                    formatted_text: "回収したテキスト。",
                    outcome: OUTCOME_FORMATTED,
                    outcome_reason: None,
                    stt_ms: 700,
                    format_ms: 900,
                    format_provider: None,
                    format_skip_kind: None,
                },
            )
            .expect("更新できる");
        assert_eq!(updated, 1);

        assert!(!wav.exists(), "再転写後も WAV が残っている");
        let row = db.store.get(id).expect("読める").expect("行");
        assert_eq!(row.formatted_text.as_deref(), Some("回収したテキスト。"));
        assert!(!row.has_audio, "wav_path が残っている (幽霊行の元になる)");
        assert_eq!(db.store.wav_path(id).expect("読める"), None);
    }

    fn recovered() -> TranscriptionUpdate<'static> {
        TranscriptionUpdate {
            raw_text: "回収した生転写",
            formatted_text: "回収したテキスト。",
            outcome: OUTCOME_FORMATTED,
            outcome_reason: None,
            stt_ms: 1,
            format_ms: 1,
            format_provider: None,
            format_skip_kind: None,
        }
    }

    /// `condition` に当たる更新を失敗させる (ディスク不足やロックの代わり)。
    fn refuse_updates(db: &TempDb, condition: &str) {
        db.store
            .connect()
            .expect("開ける")
            .execute_batch(&format!(
                "CREATE TRIGGER refuse BEFORE UPDATE ON sessions WHEN {condition}
                 BEGIN SELECT RAISE(ABORT, '書けない'); END;"
            ))
            .expect("仕込める");
    }

    fn allow_updates(db: &TempDb) {
        db.store
            .connect()
            .expect("開ける")
            .execute_batch("DROP TRIGGER refuse")
            .expect("外せる");
    }

    #[test]
    fn the_audio_survives_when_the_transcript_cannot_be_saved() {
        let db = TempDb::new("retranscribe-refused");
        let (id, wav) = seed_pending(&db, "refused");
        refuse_updates(&db, "1");

        db.store
            .update_transcription(id, &recovered())
            .expect_err("保存できない");
        assert!(wav.exists(), "テキストも録音も残らない");
        let row = db.store.get(id).expect("読める").expect("行");
        assert_eq!(row.outcome, OUTCOME_UNTRANSCRIBED);
        assert!(row.has_audio, "再転写をやり直せない");

        // 書けるようになれば、同じ録音でやり直せる。
        allow_updates(&db);
        assert_eq!(
            db.store.update_transcription(id, &recovered()).expect("書ける"),
            1
        );
        assert!(!wav.exists());
    }

    /// ファイルを消した後で止まっても、次の準備で通常の行に収束する。
    #[test]
    fn an_unfinished_release_is_completed_later() {
        let db = TempDb::new("release-unfinished");
        let (id, wav) = seed_pending(&db, "unfinished");
        let (pending, pending_wav) = seed_pending(&db, "still-pending");
        refuse_updates(&db, "NEW.wav_path IS NULL");

        assert_eq!(
            db.store
                .update_transcription(id, &recovered())
                .expect("テキストは書けている"),
            1
        );
        assert!(!wav.exists());
        let row = db.store.get(id).expect("読める").expect("行");
        assert_eq!(row.formatted_text.as_deref(), Some("回収したテキスト。"));
        assert!(row.has_audio);
        // DB の失敗は伝える。黙ると、済んだものとして試し直されない。
        db.store
            .release_transcribed_audio()
            .expect_err("まだ書けない");

        allow_updates(&db);
        assert_eq!(db.store.release_transcribed_audio().expect("片付く"), 1);
        assert_eq!(db.store.wav_path(id).expect("読める"), None);
        // まだ転写していない録音には触れない。
        assert!(pending_wav.exists());
        assert!(db.store.wav_path(pending).expect("読める").is_some());
    }

    /// 全消去の途中で取り込まれた録音は、行だけ消さない。
    /// 消すと、残ったファイルが次の起動で履歴に戻る。
    #[test]
    fn clearing_spares_a_recording_that_arrives_midway() {
        let db = TempDb::new("clear-midway");
        db.store.insert(&draft(1)).expect("書ける");
        let (_, wav) = seed_pending(&db, "listed");
        let owned = db.store.rows_with_audio().expect("読める");
        let (late, late_wav) = seed_pending(&db, "late");

        let removal = db.store.clear_rows(owned).expect("消せる");
        assert_eq!((removal.rows, removal.wavs_removed), (2, 1));
        assert!(!wav.exists());
        assert!(late_wav.exists());
        assert!(
            db.store.get(late).expect("読める").is_some(),
            "持ち主のいないファイルになった"
        );
    }

    /// 消せないファイルは、行が持ち主のまま残る (孤児にしない)。
    #[test]
    fn a_file_that_cannot_be_removed_keeps_its_owner() {
        let db = TempDb::new("release-stuck");
        let (id, wav) = seed_pending(&db, "stuck");
        // フォルダは remove_file で消せない。
        std::fs::remove_file(&wav).expect("消せる");
        std::fs::create_dir(&wav).expect("作れる");

        assert_eq!(
            db.store.update_transcription(id, &recovered()).expect("書ける"),
            1
        );
        let row = db.store.get(id).expect("読める").expect("行");
        assert_eq!(row.formatted_text.as_deref(), Some("回収したテキスト。"));
        assert!(row.has_audio, "持ち主のいないファイルになった");
        assert_eq!(db.store.release_transcribed_audio().expect("続ける"), 0);
    }

    /// M-2 回帰: 再転写 → 保持期限 の順でテキストが失われないこと。
    ///
    /// 「期限で行が消える → 残った WAV が未転写として復活する」の
    /// 一段上のループを塞げているかを見る。
    #[test]
    fn retranscribed_text_survives_the_retention_pass() {
        let db = TempDb::new("retranscribe-retention");
        let (id, wav) = seed_pending(&db, "old-recovered");

        db.store
            .update_transcription(
                id,
                &TranscriptionUpdate {
                    raw_text: "生",
                    formatted_text: "回収済みのテキスト。",
                    outcome: OUTCOME_FORMATTED,
                    outcome_reason: None,
                    stt_ms: 1,
                    format_ms: 1,
                    format_provider: None,
                    format_skip_kind: None,
                },
            )
            .expect("更新できる");

        // 保持期限を執行する (この行はまだ新しいので消えない)。
        assert_eq!(db.store.purge_older_than(30).expect("消せる"), 0);
        let row = db.store.get(id).expect("読める").expect("行");
        assert_eq!(row.formatted_text.as_deref(), Some("回収済みのテキスト。"));

        // WAV は既に無いので、再取り込みで幽霊行が湧くこともない。
        assert!(!wav.exists());
    }

    /// 保持期限は「WAV を持っている行」を消さない。
    ///
    /// 判定を outcome ではなく wav_path で行うのが要点 —
    /// 再転写でファイルを手放せなかった行も守られる。
    #[test]
    fn retention_never_touches_rows_that_still_own_audio() {
        let db = TempDb::new("retention-owns-audio");
        let day = 24 * 60 * 60 * 1_000u64;
        let (pending_id, _) = seed_pending(&db, "still-owned");

        // 古い時刻へ書き換える (期限の対象になる年代)。
        {
            let conn = db.store.connect().expect("開ける");
            conn.execute(
                "UPDATE sessions SET started_at_ms = ?2 WHERE id = ?1",
                params![pending_id, (now_ms() - 400 * day) as i64],
            )
            .expect("更新できる");
        }
        let old_plain = db
            .store
            .insert(&draft(now_ms() - 400 * day))
            .expect("書ける");

        assert_eq!(db.store.purge_older_than(30).expect("消せる"), 1);
        assert!(
            db.store.get(pending_id).expect("読める").is_some(),
            "音声を持つ行が消された (取り込み → 削除の無限ループになる)"
        );
        assert!(db.store.get(old_plain).expect("読める").is_none());
    }

    /// 削除中に行が消えていた場合、更新は 0 行を返す (静かに成功しない)。
    #[test]
    fn updating_a_deleted_row_reports_zero() {
        let db = TempDb::new("update-deleted");
        let (id, _) = seed_pending(&db, "vanishing");
        db.store.delete(id).expect("消せる");

        let updated = db
            .store
            .update_transcription(
                id,
                &TranscriptionUpdate {
                    raw_text: "生",
                    formatted_text: "整形",
                    outcome: OUTCOME_FORMATTED,
                    outcome_reason: None,
                    stt_ms: 1,
                    format_ms: 1,
                    format_provider: None,
                    format_skip_kind: None,
                },
            )
            .expect("エラーにはしない");
        assert_eq!(updated, 0, "消えた行への更新が成功扱いになっている");
    }

    #[test]
    fn removing_missing_files_is_not_an_error() {
        // 既に無い = 目的 (残っていないこと) は達成されている。
        let dir = std::env::temp_dir().join(format!("nox-history-nofile-{}", std::process::id()));
        let path = dir.join("does-not-exist.wav");
        assert!(remove_wav_files(&path.to_string_lossy()).is_ok());
    }

    // --- ダッシュボード集計 ---

    #[test]
    fn get_dashboard_stats_with_empty_history_returns_zeros() {
        let db = TempDb::new("dashboard-empty");
        let stats = db.store.get_dashboard_stats(35).expect("集計できる");
        assert_eq!(stats.total_chars, 0);
        assert_eq!(stats.total_sessions, 0);
        assert_eq!(stats.total_recording_time_ms, 0);
        assert_eq!(stats.time_saved_ms, 0);
        assert!(stats.daily_stats.is_empty());
    }

    #[test]
    fn get_dashboard_stats_with_non_empty_history_calculates_correctly() {
        let db = TempDb::new("dashboard-nonempty");
        // Insert some sessions with known data
        let mut d1 = draft(1_700_000_000_000);
        d1.duration_ms = 2_000;
        d1.raw_text = Some("こんにちは".to_string());
        d1.formatted_text = Some("こんにちは。".to_string());
        db.store.insert(&d1).expect("書ける");

        let mut d2 = draft(1_700_000_000_100);
        d2.duration_ms = 3_000;
        d2.raw_text = Some("さようなら".to_string());
        d2.formatted_text = None;
        db.store.insert(&d2).expect("書ける");

        let stats = db.store.get_dashboard_stats(35).expect("集計できる");

        // total_chars: "こんにちは。" (6) + "さようなら" (5) = 11
        assert_eq!(stats.total_chars, 11);
        // total_sessions: 2
        assert_eq!(stats.total_sessions, 2);
        // total_recording_time_ms: 2000 + 3000 = 5000
        assert_eq!(stats.total_recording_time_ms, 5_000);
        // time_saved_ms: (11 / 35 * 60000) - 5000 = (11 * 60000 / 35) - 5000
        // = (660000 / 35) - 5000 = 18857 - 5000 = 13857 (approximately)
        let expected_typing_time_ms = (11_f64 / 35.0 * 60000.0) as i64;
        let expected_time_saved = expected_typing_time_ms - 5_000;
        assert_eq!(stats.time_saved_ms, expected_time_saved);
        // daily_stats should have entries
        assert!(!stats.daily_stats.is_empty());
    }

    // --- マイグレーション ---

    #[test]
    fn initialize_is_idempotent() {
        let db = TempDb::new("migrate-idempotent");
        let id = db.store.insert(&draft(1)).expect("書ける");
        // 起動のたびに走る。既存データを壊さない。
        db.store.initialize().expect("再初期化できる");
        db.store.initialize().expect("再初期化できる");
        assert!(db.store.get(id).expect("読める").is_some());
    }

    #[test]
    fn migration_stamps_the_schema_version() {
        let db = TempDb::new("migrate-version");
        let conn = db.store.connect().expect("開ける");
        let version: i64 = conn
            .query_row("PRAGMA user_version", [], |row| row.get(0))
            .expect("読める");
        assert_eq!(version, SCHEMA_VERSION);
    }

    #[test]
    fn a_fresh_database_migrates_from_zero() {
        let db = TempDb::new("migrate-fresh");
        // TempDb は initialize 済み。素の接続で版 0 から上がることを確認する。
        let conn = db.store.connect().expect("開ける");
        conn.pragma_update(None, "user_version", 0i64)
            .expect("戻せる");
        conn.execute_batch("DROP TABLE sessions").expect("落とせる");
        drop(conn);

        db.store.initialize().expect("再作成できる");
        assert_eq!(db.store.count().expect("読める"), 0);
        db.store.insert(&draft(1)).expect("書ける");
    }

    #[test]
    fn a_version_one_database_gains_the_style_column_without_losing_rows() {
        // 版 1 の DB (style_profile 列が無い) を作り直さずに移行する。
        // ここに入っているのは利用者の発話そのもので、失えば戻らない。
        let db = TempDb::new("migrate-v2");
        let conn = db.store.connect().expect("開ける");
        conn.execute_batch("DROP TABLE sessions").expect("落とせる");
        conn.execute_batch(
            "CREATE TABLE sessions (
                 id              INTEGER PRIMARY KEY AUTOINCREMENT,
                 started_at_ms   INTEGER NOT NULL,
                 duration_ms     INTEGER NOT NULL,
                 target_process  TEXT    NOT NULL,
                 target_hwnd     INTEGER NOT NULL,
                 raw_text        TEXT,
                 formatted_text  TEXT,
                 outcome         TEXT    NOT NULL,
                 outcome_reason  TEXT,
                 stt_ms          INTEGER,
                 format_ms       INTEGER,
                 inject_outcome  TEXT,
                 clipboard_state TEXT,
                 wav_path        TEXT,
                 created_at_ms   INTEGER NOT NULL
             );
             INSERT INTO sessions
                 (started_at_ms, duration_ms, target_process, target_hwnd,
                  raw_text, formatted_text, outcome, created_at_ms)
             VALUES (1, 2, 'notepad.exe', 3, '生', '整形', 'formatted', 4);",
        )
        .expect("旧スキーマを作れる");
        conn.pragma_update(None, "user_version", 1i64).expect("戻せる");
        drop(conn);

        db.store.initialize().expect("移行できる");
        assert_eq!(db.store.count().expect("読める"), 1, "行が消えた");
        let row = &db.store.recent(10, None).expect("読める")[0];
        assert_eq!(row.raw_text.as_deref(), Some("生"));
        // 既存行は「記録していない」= NULL。未一致 ("") と混ぜない。
        assert_eq!(row.style_profile, None);
        // 以後の行にはちゃんと入る。
        db.store.insert(&draft(9)).expect("書ける");
        let newest = &db.store.recent(1, None).expect("読める")[0];
        assert_eq!(newest.style_profile.as_deref(), Some("chat.slack"));
    }

    /// 版 2 (公開済みの版が作る DB) からの移行。行を失わず、列だけ増える。
    #[test]
    fn a_version_two_database_gains_the_format_columns_without_losing_rows() {
        let db = TempDb::new("migrate-v3");
        let conn = db.store.connect().expect("開ける");
        // 版 3 で足した列を落として、版 2 の形に戻す。
        conn.execute_batch(
            "ALTER TABLE sessions DROP COLUMN format_provider;
             ALTER TABLE sessions DROP COLUMN format_skip_kind;
             INSERT INTO sessions
                 (started_at_ms, duration_ms, target_process, target_hwnd, raw_text,
                  formatted_text, outcome, outcome_reason, created_at_ms, style_profile)
             VALUES (1, 2, 'notepad.exe', 3, '生', '整形', 'fallback_formatted',
                     'Gemini のサーバエラー (503)', 4, '');
             PRAGMA user_version = 2;",
        )
        .expect("旧スキーマを作れる");
        drop(conn);

        db.store.initialize().expect("移行できる");
        // もう一度起動しても壊れない (列を 2 度足そうとしない)。
        db.store.initialize().expect("再初期化できる");
        let rows = db.store.recent(10, None).expect("読める");
        assert_eq!(rows.len(), 1, "行が消えた");
        assert_eq!(rows[0].raw_text.as_deref(), Some("生"));
        assert_eq!(rows[0].style_profile.as_deref(), Some(""));
        // どの控えだったかは分からない。推測で埋めない。
        assert_eq!(rows[0].format_provider, None);
        assert_eq!(rows[0].format_skip_kind, None);
    }

    /// 起動時の移行に失敗しても、次の操作が移行からやり直す。
    #[test]
    fn a_failed_migration_is_retried_by_the_next_operation() {
        let db = TempDb::new("migrate-retry");
        let conn = db.store.connect().expect("開ける");
        // 版 2 の形に戻し、表の名前を変えて移行を失敗させる。
        conn.execute_batch(
            "ALTER TABLE sessions DROP COLUMN format_provider;
             ALTER TABLE sessions DROP COLUMN format_skip_kind;
             ALTER TABLE sessions RENAME TO hidden;
             PRAGMA user_version = 2;",
        )
        .expect("仕込める");
        let err = db.store.initialize().expect_err("移行できない");
        assert!(matches!(err, HistoryError::Migrate(_)), "{err:?}");
        assert_eq!(schema_version(&conn).expect("読める"), 2);

        conn.execute_batch("ALTER TABLE hidden RENAME TO sessions")
            .expect("戻せる");
        drop(conn);
        // `initialize` を呼び直さなくても保存できる。
        let id = db.store.insert(&draft(1)).expect("保存できる");
        assert!(db.store.get(id).expect("読める").is_some());
    }

    /// 0.9.0 までの移行が、列を足した後・版を上げる前に止まった DB。
    #[test]
    fn a_half_migrated_database_recovers() {
        let db = TempDb::new("migrate-half");
        let conn = db.store.connect().expect("開ける");
        conn.execute_batch(
            "ALTER TABLE sessions DROP COLUMN format_provider;
             ALTER TABLE sessions DROP COLUMN format_skip_kind;
             PRAGMA user_version = 1;",
        )
        .expect("仕込める");
        drop(conn);

        db.store.initialize().expect("style_profile を 2 度足さない");
        db.store.insert(&draft(1)).expect("保存できる");
    }

    /// 途中で失敗した移行は丸ごと戻る。列だけ増えた状態を残さない。
    #[test]
    fn a_migration_that_fails_midway_leaves_nothing_behind() {
        let db = TempDb::new("migrate-atomic");
        let conn = db.store.connect().expect("開ける");
        // 版 2 の列は足せるが、版 3 の列は上限 (2,000 列) で足せない表にする。
        let filler: String = (0..1_999).map(|i| format!("c{i},")).collect();
        conn.execute_batch(&format!(
            "DROP TABLE sessions;
             CREATE TABLE sessions ({}started_at_ms);
             PRAGMA user_version = 1;",
            filler.replacen("c0,", "", 1)
        ))
        .expect("仕込める");

        db.store.initialize().expect_err("版 3 の列を足せない");
        assert_eq!(schema_version(&conn).expect("読める"), 1);
        let added: bool = conn
            .query_row(
                "SELECT EXISTS (SELECT 1 FROM pragma_table_info('sessions')
                                 WHERE name = 'style_profile')",
                [],
                |row| row.get(0),
            )
            .expect("読める");
        assert!(!added, "版は古いまま、列だけが残った");
    }

    /// 画面とワーカーが同時に古い DB を開いても、どちらも失敗しない。
    #[test]
    fn concurrent_operations_survive_a_migration() {
        let db = TempDb::new("migrate-race");
        let conn = db.store.connect().expect("開ける");
        conn.execute_batch(
            "ALTER TABLE sessions DROP COLUMN format_provider;
             ALTER TABLE sessions DROP COLUMN format_skip_kind;
             PRAGMA user_version = 2;",
        )
        .expect("仕込める");
        drop(conn);

        std::thread::scope(|scope| {
            for i in 0..4 {
                let store = &db.store;
                scope.spawn(move || store.insert(&draft(i)).expect("保存できる"));
            }
        });
        assert_eq!(db.store.count().expect("読める"), 4);
    }

    /// 採用した提供元と、主を採らなかった理由の種類が往復すること。
    /// 一覧 (`search`) と 1 件 (`get`) の両方で確かめる (列の並びを共有しない)。
    #[test]
    fn the_adopted_provider_survives_a_round_trip() {
        let db = TempDb::new("format-provider");
        let mut d = draft(1);
        d.outcome = OUTCOME_FALLBACK_FORMATTED.to_string();
        d.format_provider = Some("groq".to_string());
        d.format_skip_kind = Some("slow".to_string());
        let id = db.store.insert(&d).expect("書ける");
        let one = db.store.get(id).expect("読める").expect("ある");
        assert_eq!(one.format_provider.as_deref(), Some("groq"));
        assert_eq!(one.format_skip_kind.as_deref(), Some("slow"));
        assert_eq!(db.store.recent(1, None).expect("読める")[0], one);

        // 再転写で主が整形できたら、前の印を残さない。
        db.store
            .update_transcription(
                id,
                &TranscriptionUpdate {
                    raw_text: "生",
                    formatted_text: "整形",
                    outcome: OUTCOME_FORMATTED,
                    outcome_reason: None,
                    stt_ms: 1,
                    format_ms: 1,
                    format_provider: Some("gemini"),
                    format_skip_kind: None,
                },
            )
            .expect("更新できる");
        let after = db.store.get(id).expect("読める").expect("ある");
        assert_eq!(after.format_provider.as_deref(), Some("gemini"));
        assert_eq!(after.format_skip_kind, None);
    }

    #[test]
    fn an_unmatched_profile_is_stored_as_empty_not_null() {
        let db = TempDb::new("style-empty");
        let mut d = draft(1);
        d.style_profile = Some(String::new());
        let id = db.store.insert(&d).expect("書ける");
        let row = db.store.get(id).expect("読める").expect("ある");
        assert_eq!(
            row.style_profile.as_deref(),
            Some(""),
            "未一致が NULL に潰れると「古い行」と区別できない"
        );
    }

    #[test]
    fn process_usage_counts_targets_case_insensitively() {
        let db = TempDb::new("usage");
        for (process, times) in [("Slack.exe", 3), ("slack.EXE", 2), ("figma.exe", 4)] {
            for i in 0..times {
                let mut d = draft(i as u64 + 1);
                d.target_process = process.to_string();
                db.store.insert(&d).expect("書ける");
            }
        }
        // 空の挿入先 (前景が取れなかった録音) は数えない。
        let mut blank = draft(99);
        blank.target_process = String::new();
        db.store.insert(&blank).expect("書ける");

        let usage = db.store.process_usage(10).expect("読める");
        assert_eq!(usage.len(), 2, "{usage:?}");
        // 表記ゆれを畳んだので slack が 5 件で首位。
        assert_eq!(usage[0].process, "slack.exe");
        assert_eq!(usage[0].sessions, 5);
        assert_eq!(usage[1].process, "figma.exe");
        assert_eq!(usage[1].sessions, 4);
    }

    #[test]
    fn process_usage_on_an_empty_database_is_empty_not_an_error() {
        // 0 件と「読めなかった」を混同しないための境界。
        let db = TempDb::new("usage-empty");
        assert!(db.store.process_usage(10).expect("読める").is_empty());
    }

    #[test]
    fn a_newer_schema_is_refused_rather_than_corrupted() {
        // 将来版の DB を古いアプリで開いたら、勝手に触らず止める。
        let db = TempDb::new("migrate-newer");
        let conn = db.store.connect().expect("開ける");
        conn.pragma_update(None, "user_version", SCHEMA_VERSION + 1)
            .expect("上げられる");
        drop(conn);

        let err = db.store.initialize().expect_err("拒否される");
        assert!(matches!(err, HistoryError::Migrate(_)), "{err:?}");
        assert!(err.to_string().contains("新しい"), "{err}");

        // 旧版へ戻した人の保存と一覧は止めない。版にも触らない。
        let id = db.store.insert(&draft(1)).expect("保存できる");
        assert!(db.store.get(id).expect("読める").is_some());
        let conn = db.store.connect().expect("開ける");
        assert_eq!(schema_version(&conn).expect("読める"), SCHEMA_VERSION + 1);
    }
}
