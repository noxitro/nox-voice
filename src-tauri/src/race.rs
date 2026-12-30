//! 整形を複数の提供元で**同時に**走らせ、優先順位と待ち期限で 1 つを採る。
//!
//! 設計と実測の根拠は design.md「整形を同時に走らせる」。
//!
//! # 採用規則 ([`decide`])
//!
//! 1. 成功した社があり、それより優先度の高い社が**すべて失敗で決着**していたら、
//!    その社を採る (待つ相手がもういない)
//! 2. [`Timing::preferred_wait`] を過ぎたら、成功している中で最も優先度の高い社を
//!    採る。まだ 1 つも成功していなければ、最初に成功した社を採る
//! 3. すべて失敗したら、生転写へ落ちる (design.md R2)
//!
//! 直列 ([`crate::pipeline::format_with_fallback`]) では、主が黙り込むと
//! **主の見切り (6 秒) + 控えの所要**を毎回待っていた。同時に投げておけば、
//! 主が黙り込んだときの待ち時間は規則 2 の期限で頭打ちになる。
//!
//! # `thread::scope` を使わない
//!
//! scope は全スレッドの終了を待つので、採用した後も遅い社が終わるまで
//! (最長 [`Timing::horizon`]) 返れない。それでは同時に投げた意味が消える。
//! スレッドは切り離し、採用が決まった時点で返る。残りは自分のタイムアウトで
//! 終わり、結果は捨てる (状態は共有していないので害は無い)。

use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde::Serialize;

use crate::config::FormatProvider;
use crate::dictionary::DictionaryEntry;
use crate::format::{provider_reason, FormatError, FormatRequest, TextFormatter};

/// 待ち時間の決めごと。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Timing {
    /// 優先度の高い社を待つ上限。これを過ぎたら、届いている中から選ぶ。
    pub preferred_wait: Duration,
    /// 競走全体の絶対期限。これを過ぎても決着しない社は失敗とみなす。
    pub horizon: Duration,
}

/// 本番の値。
///
/// - `preferred_wait` = 2.0 秒: 主 (Gemini) が健全なら待つ価値がある長さ。
///   2026-12 の履歴では主の成功 121 件のうち 21 件 (17%) がこれを超えていて、
///   その分は控えの結果になる。1.5 秒に縮めると 26% に増える
/// - `horizon` = 8 秒: 控えの 1 回分のタイムアウトと同じ。直列の最悪
///   (22.5 秒、3 段なら 30.5 秒) に対する上限になる
pub const TIMING: Timing = Timing {
    preferred_wait: Duration::from_millis(2_000),
    horizon: Duration::from_secs(8),
};

/// 競走に出る 1 社。**並びが優先順位** (先頭が 1 位)。
#[derive(Clone)]
pub struct Contender {
    pub provider: FormatProvider,
    /// 切り離したスレッドへ渡すので、借用ではなく `Arc` で持つ。
    pub formatter: Arc<dyn TextFormatter>,
}

/// 優先 1 位を採らなかった理由の種類。
///
/// 「遅かった」と「落ちた」を分けて残すのは、主の障害を後から数えるため。
/// 分けないと、主が健全なのに少し遅かっただけの録音が障害の件数に混ざる。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SkipKind {
    /// 失敗で決着した (絶対期限までに返らなかった場合を含む)。
    Failed,
    /// 失敗はしていないが、採用を決めた時点でまだ返っていなかった。
    Slow,
}

impl SkipKind {
    /// 履歴の `format_skip_kind` 列に入れる印。
    pub fn id(self) -> &'static str {
        match self {
            SkipKind::Failed => "failed",
            SkipKind::Slow => "slow",
        }
    }
}

/// 優先 1 位を採らなかったことの記録。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Skip {
    pub kind: SkipKind,
    /// 先頭は必ず 1 位の理由 (小窓は最初の「:」で切って 1 行に収める)。
    pub reason: String,
}

/// 競走の結末。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RaceResult {
    /// 採用した提供元と整形結果。`None` ならすべて失敗した。
    pub adopted: Option<(FormatProvider, String)>,
    /// 1 位を採用したときだけ `None`。
    pub skip: Option<Skip>,
}

/// 1 社の進み具合 ([`decide`] の入力)。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Progress {
    Pending,
    Succeeded,
    Failed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Decision {
    /// この添字の社を採る。
    Adopt(usize),
    AllFailed,
}

/// 採用規則 (純関数)。まだ決められないなら `None`。
///
/// `progress` は優先順位の順。絶対期限の扱いは呼び出し側が受け持つ
/// (期限を過ぎた社を `Failed` にしてから渡す)。
fn decide(progress: &[Progress], elapsed: Duration, preferred_wait: Duration) -> Option<Decision> {
    for (index, state) in progress.iter().enumerate() {
        match state {
            Progress::Failed => {}
            // ここより上は全員失敗している (規則 1)。
            Progress::Succeeded => return Some(Decision::Adopt(index)),
            Progress::Pending if elapsed < preferred_wait => return None,
            // 期限を過ぎた。待たずに、届いている中で最も上を採る (規則 2)。
            Progress::Pending => {
                return progress
                    .iter()
                    .position(|p| *p == Progress::Succeeded)
                    .map(Decision::Adopt)
            }
        }
    }
    Some(Decision::AllFailed)
}

/// 1 社の状態 (結果つき)。
enum State {
    Pending,
    Succeeded(String),
    Failed(FormatError),
}

impl State {
    fn progress(&self) -> Progress {
        match self {
            State::Pending => Progress::Pending,
            State::Succeeded(_) => Progress::Succeeded,
            State::Failed(_) => Progress::Failed,
        }
    }

    /// 決着していなければ、この失敗で決着させる。
    fn fail_if_pending(&mut self, error: impl FnOnce() -> FormatError) {
        if matches!(self, State::Pending) {
            *self = State::Failed(error());
        }
    }
}

/// [`FormatRequest`] の所有型。切り離したスレッドへ渡すために要る。
struct OwnedRequest {
    raw: String,
    dictionary: Vec<DictionaryEntry>,
    style: Option<String>,
    app: Option<String>,
    context: Option<String>,
    rules: Option<String>,
}

impl OwnedRequest {
    fn new(request: &FormatRequest<'_>) -> Self {
        // `..` で省かない。項目が増えたときに、同時方式でだけ
        // 渡し忘れる事故をコンパイルエラーで止める。
        let FormatRequest {
            raw,
            dictionary,
            style,
            app,
            context,
            rules,
        } = *request;
        Self {
            raw: raw.to_string(),
            dictionary: dictionary.to_vec(),
            style: style.map(str::to_string),
            app: app.map(str::to_string),
            context: context.map(str::to_string),
            rules: rules.map(str::to_string),
        }
    }

    fn as_request(&self) -> FormatRequest<'_> {
        FormatRequest {
            raw: &self.raw,
            dictionary: &self.dictionary,
            style: self.style.as_deref(),
            app: self.app.as_deref(),
            context: self.context.as_deref(),
            rules: self.rules.as_deref(),
        }
    }
}

/// 全部へ同時に投げ、採用が決まった時点で返る。
pub fn run(contenders: &[Contender], request: &FormatRequest<'_>, timing: Timing) -> RaceResult {
    let started = Instant::now();
    let request = Arc::new(OwnedRequest::new(request));
    let (tx, rx) = mpsc::channel::<(usize, Result<String, FormatError>)>();

    let mut states: Vec<State> = Vec::with_capacity(contenders.len());
    for (index, contender) in contenders.iter().enumerate() {
        let provider = contender.provider;
        let formatter = Arc::clone(&contender.formatter);
        let request = Arc::clone(&request);
        let tx = tx.clone();
        let spawned = std::thread::Builder::new()
            .name(format!("nox-format-{}", provider.id()))
            .spawn(move || {
                let result = formatter.format(&request.as_request());
                // 送る前に要約を作る (送ると結果の所有権が移る)。本文は出さない。
                let summary = match &result {
                    Ok(_) => "成功".to_string(),
                    Err(e) => provider_reason(e, provider.name()),
                };
                let elapsed = started.elapsed().as_millis();
                if tx.send((index, result)).is_err() {
                    // 受け手はもう採用を終えている。所要時間だけ残しておくと、
                    // 待ち期限の値を後から見直せる。
                    log::info!(
                        "{} の整形は採用の後に届いたため使いません: {summary} / {elapsed} ms",
                        provider.name()
                    );
                }
            });
        states.push(match spawned {
            Ok(_) => State::Pending,
            Err(e) => State::Failed(FormatError::Network(format!(
                "整形のスレッドを起動できません: {e}"
            ))),
        });
    }
    // 手元の送信側を落とす。残っていると「全スレッドが終わった」を検出できない。
    drop(tx);

    loop {
        let elapsed = started.elapsed();
        if elapsed >= timing.horizon {
            for state in &mut states {
                state.fail_if_pending(|| FormatError::Timeout);
            }
        }
        let progress: Vec<Progress> = states.iter().map(State::progress).collect();
        if let Some(decision) = decide(&progress, elapsed, timing.preferred_wait) {
            return conclude(contenders, states, decision, elapsed);
        }

        // 次に判断が変わりうる時刻まで待つ。
        let next = if elapsed < timing.preferred_wait {
            timing.preferred_wait
        } else {
            timing.horizon
        };
        match rx.recv_timeout(next.saturating_sub(elapsed)) {
            Ok((index, Ok(text))) => states[index] = State::Succeeded(text),
            Ok((index, Err(error))) => states[index] = State::Failed(error),
            Err(RecvTimeoutError::Timeout) => {}
            // 全スレッドが終わったのに決着していない社がある = 途中で落ちた。
            // 期限まで待っても何も届かないので、ここで失敗にする。
            Err(RecvTimeoutError::Disconnected) => {
                for state in &mut states {
                    state.fail_if_pending(|| {
                        FormatError::Decode("整形の処理が途中で終わりました".to_string())
                    });
                }
            }
        }
    }
}

/// 決まった採用から結末を組み立てる。
fn conclude(
    contenders: &[Contender],
    states: Vec<State>,
    decision: Decision,
    elapsed: Duration,
) -> RaceResult {
    let adopted_index = match decision {
        Decision::Adopt(index) => Some(index),
        Decision::AllFailed => None,
    };
    // 採用した社より上 (全滅なら全部) が「採らなかった社」。
    let passed_over = adopted_index.unwrap_or(states.len());
    let skip = explain(contenders, &states[..passed_over], elapsed);
    let adopted = adopted_index.and_then(|index| {
        match states.into_iter().nth(index) {
            Some(State::Succeeded(text)) => Some((contenders[index].provider, text)),
            // `decide` は成功した社しか選ばない。万一崩れても生転写へ落ちる。
            _ => None,
        }
    });
    RaceResult { adopted, skip }
}

/// 採らなかった社の理由を、優先順につなげる。誰も飛ばしていなければ `None`。
///
/// 書式は直列 ([`crate::pipeline::format_with_fallback`]) と揃える:
/// 1 位の理由が先頭で、2 位以下は `。控えの{提供元}も失敗: {理由}`。
fn explain(contenders: &[Contender], passed_over: &[State], elapsed: Duration) -> Option<Skip> {
    let mut skip: Option<Skip> = None;
    for (contender, state) in contenders.iter().zip(passed_over) {
        let name = contender.provider.name();
        let (kind, reason) = match state {
            State::Failed(error) => (SkipKind::Failed, provider_reason(error, name)),
            // 成功した社がここに来ることは無いが、来たら「使わなかった」だけ。
            State::Pending | State::Succeeded(_) => (
                SkipKind::Slow,
                format!(
                    "{name} が {:.1} 秒待っても返りませんでした",
                    elapsed.as_secs_f32()
                ),
            ),
        };
        match &mut skip {
            None => skip = Some(Skip { kind, reason }),
            Some(first) => {
                let verb = match kind {
                    SkipKind::Failed => "失敗",
                    SkipKind::Slow => "時間切れ",
                };
                first
                    .reason
                    .push_str(&format!("。控えの{name}も{verb}: {reason}"));
            }
        }
    }
    skip
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Mutex;

    use FormatProvider::{Gemini, Groq, OpenRouter};

    const PREF: Duration = TIMING.preferred_wait;
    const HORIZON: Duration = TIMING.horizon;

    fn ms(value: u64) -> Duration {
        Duration::from_millis(value)
    }

    // --- 採用規則 (純関数) ---

    /// 決着の列: (社の添字, 時刻, 成功したか)。
    type Events = Vec<(usize, Duration, bool)>;

    /// 決着の列を時刻順に流し、「だれを、いつ採ったか」を求める。
    /// スレッドも時計も使わない。
    fn simulate(providers: usize, mut events: Events) -> (Option<usize>, Duration) {
        events.sort_by_key(|(_, at, _)| *at);
        let mut progress = vec![Progress::Pending; providers];
        // 判断が変わりうる時刻: 決着・待ち期限・絶対期限。
        let mut ticks: Vec<Duration> = events.iter().map(|(_, at, _)| *at).collect();
        ticks.extend([Duration::ZERO, PREF, HORIZON]);
        ticks.sort_unstable();
        for now in ticks {
            for (index, at, ok) in &events {
                // 絶対期限ちょうど以降の決着は間に合っていない。
                if *at <= now && *at < HORIZON && progress[*index] == Progress::Pending {
                    progress[*index] = if *ok {
                        Progress::Succeeded
                    } else {
                        Progress::Failed
                    };
                }
            }
            if now >= HORIZON {
                for state in &mut progress {
                    if *state == Progress::Pending {
                        *state = Progress::Failed;
                    }
                }
            }
            match decide(&progress, now, PREF) {
                Some(Decision::Adopt(index)) => return (Some(index), now),
                Some(Decision::AllFailed) => return (None, now),
                None => {}
            }
        }
        unreachable!("絶対期限までに必ず決まる");
    }

    #[test]
    fn the_adoption_table_from_the_design() {
        // (何が起きたか, 決着の列, 採用, 採用時刻)。並びは Gemini, Groq, OpenRouter。
        let table: Vec<(&str, Events, Option<usize>, Duration)> = vec![
            (
                "通常: Gemini が先に成功",
                vec![
                    (0, ms(1_100), true),
                    (1, ms(600), true),
                    (2, ms(1_300), true),
                ],
                Some(0),
                ms(1_100),
            ),
            (
                "Gemini が即座に落ち、Groq が成功 (規則 1)",
                vec![(0, ms(300), false), (1, ms(600), true)],
                Some(1),
                ms(600),
            ),
            (
                "Groq が先に成功していて、後から Gemini が落ちた",
                vec![(1, ms(600), true), (0, ms(900), false)],
                Some(1),
                ms(900),
            ),
            (
                "Gemini が無応答、Groq が成功 (規則 2)",
                vec![(1, ms(600), true)],
                Some(1),
                PREF,
            ),
            (
                "Gemini が 2.3 秒で成功するが、待たない",
                vec![(1, ms(600), true), (0, ms(2_300), true)],
                Some(1),
                PREF,
            ),
            (
                "待ち期限ちょうどに Gemini が届いたら Gemini",
                vec![(1, ms(600), true), (0, PREF, true)],
                Some(0),
                PREF,
            ),
            (
                "Gemini と Groq が落ち、OpenRouter が先に成功していた",
                vec![(2, ms(500), true), (0, ms(700), false), (1, ms(900), false)],
                Some(2),
                ms(900),
            ),
            (
                "Gemini だけ無応答なら、OpenRouter より Groq を採る",
                vec![(2, ms(500), true), (1, ms(1_900), true)],
                Some(1),
                PREF,
            ),
            (
                "待ち期限までに 1 社も成功していなければ、最初の成功を採る",
                vec![(2, ms(3_000), true), (1, ms(3_400), true)],
                Some(2),
                ms(3_000),
            ),
            (
                "Gemini だけが遅れて成功",
                vec![
                    (0, ms(4_000), true),
                    (1, ms(500), false),
                    (2, ms(500), false),
                ],
                Some(0),
                ms(4_000),
            ),
            (
                "すべて失敗",
                vec![
                    (0, ms(400), false),
                    (1, ms(700), false),
                    (2, ms(500), false),
                ],
                None,
                ms(700),
            ),
            ("どこも返さない", vec![], None, HORIZON),
            (
                "同時に決着したら優先順位の高いほう",
                vec![(2, ms(800), true), (1, ms(800), true), (0, ms(800), true)],
                Some(0),
                ms(800),
            ),
        ];
        for (what, events, adopted, at) in table {
            assert_eq!(simulate(3, events), (adopted, at), "{what}");
        }
    }

    /// 既定の構成は OpenRouter のキーが空なので、2 社になる。
    #[test]
    fn two_providers_follow_the_same_rules() {
        assert_eq!(simulate(2, vec![(0, ms(900), true)]), (Some(0), ms(900)));
        assert_eq!(simulate(2, vec![(1, ms(700), true)]), (Some(1), PREF));
        assert_eq!(
            simulate(2, vec![(0, ms(300), false), (1, ms(700), false)]),
            (None, ms(700))
        );
    }

    #[test]
    fn a_single_provider_waits_past_the_preferred_deadline() {
        // 代わりが居ないので、待ち期限を過ぎても絶対期限まで待つ。
        assert_eq!(
            simulate(1, vec![(0, ms(5_000), true)]),
            (Some(0), ms(5_000))
        );
        assert_eq!(simulate(1, vec![]), (None, HORIZON));
    }

    // --- 数値の根拠 ---

    /// 待ち期限は「健全な主を待つ長さ」。短くしすぎると、落ちていない主の
    /// 結果を捨てる録音が増える。
    #[test]
    fn the_preferred_wait_is_above_the_healthy_median_and_far_below_the_old_cutoff() {
        // 2026-12 の履歴 (主の成功 121 件): p50 1.10 秒 / p75 1.53 秒。
        const OBSERVED_P75: Duration = Duration::from_millis(1_525);
        assert!(
            PREF > OBSERVED_P75,
            "健全な回の 4 分の 1 以上を捨てることになる"
        );
        // 直列の見切り (6 秒) を待つより、はっきり短いこと。
        assert!(PREF * 2 < crate::format::FORMAT_TIMEOUT_WITH_FALLBACK);
    }

    /// 最悪の待ち時間は絶対期限で頭打ちになり、直列の最悪より短い。
    #[test]
    fn the_worst_case_is_shorter_than_the_sequential_one() {
        use crate::format_openai_compat::GROQ_FORMAT_TIMEOUT;
        let sequential = crate::format::FORMAT_TIMEOUT_WITH_FALLBACK
            + GROQ_FORMAT_TIMEOUT
            + crate::format::RETRY_BACKOFF
            + GROQ_FORMAT_TIMEOUT;
        assert!(HORIZON < sequential, "{HORIZON:?} >= {sequential:?}");
        assert_eq!(HORIZON, Duration::from_secs(8));
    }

    // --- 実行部 (偽の整形器) ---

    /// 指定した時間だけ待ってから、指定した結果を返す。
    struct Delayed {
        delay: Duration,
        result: Result<&'static str, FormatError>,
        calls: AtomicUsize,
    }

    fn contender(
        provider: FormatProvider,
        delay: Duration,
        result: Result<&'static str, FormatError>,
    ) -> Contender {
        Contender {
            provider,
            formatter: Arc::new(Delayed {
                delay,
                result,
                calls: AtomicUsize::new(0),
            }),
        }
    }

    impl TextFormatter for Delayed {
        fn format(&self, _request: &FormatRequest<'_>) -> Result<String, FormatError> {
            assert_eq!(self.calls.fetch_add(1, Ordering::SeqCst), 0, "2 回呼ばれた");
            std::thread::sleep(self.delay);
            self.result.clone().map(str::to_string)
        }
    }

    // 混んだ環境ではスレッドの起動や起床が数百ミリ秒遅れる。検査が環境の
    // 速さに左右されないよう、「待たない」ことは桁の違う長さと比べて確かめる。

    /// 「返ってこない社」が黙っている長さ。スレッドは切り離されるので、
    /// テストがこれを待つことは無い。
    const SILENCE: Duration = Duration::from_secs(30);
    /// どの期限にも掛からずに決まるはずの検査に使う。
    const PATIENT: Timing = Timing {
        preferred_wait: Duration::from_secs(20),
        horizon: Duration::from_secs(40),
    };
    /// 待ち期限で切り替わる検査に使う。
    const IMPATIENT: Timing = Timing {
        preferred_wait: Duration::from_millis(500),
        horizon: Duration::from_secs(40),
    };

    fn race(timing: Timing, contenders: &[Contender]) -> (RaceResult, Duration) {
        let request = FormatRequest {
            raw: "生転写",
            ..FormatRequest::default()
        };
        let started = Instant::now();
        let result = run(contenders, &request, timing);
        (result, started.elapsed())
    }

    fn adopted(provider: FormatProvider, text: &str) -> Option<(FormatProvider, String)> {
        Some((provider, text.to_string()))
    }

    #[test]
    fn the_first_choice_leaves_no_reason() {
        let (result, _) = race(
            PATIENT,
            &[
                contender(Gemini, ms(20), Ok("G")),
                contender(Groq, ms(0), Ok("Q")),
            ],
        );
        assert_eq!(result.adopted, adopted(Gemini, "G"));
        assert_eq!(result.skip, None, "1 位を採ったのに理由が残っている");
    }

    /// **同時方式の目的そのもの。** 遅い社の終わりを待たずに返る。
    #[test]
    fn a_silent_first_choice_does_not_hold_up_the_answer() {
        let (result, took) = race(
            IMPATIENT,
            &[
                contender(Gemini, SILENCE, Ok("遅い")),
                contender(Groq, ms(20), Ok("Q")),
            ],
        );
        assert_eq!(result.adopted, adopted(Groq, "Q"));
        assert!(
            took >= IMPATIENT.preferred_wait,
            "期限より前に見切っている: {took:?}"
        );
        assert!(took < SILENCE, "遅い社を待っている: {took:?}");
        let skip = result.skip.expect("1 位を飛ばした理由");
        assert_eq!(skip.kind, SkipKind::Slow, "落ちたのではなく遅かっただけ");
        assert!(
            skip.reason.starts_with("Gemini が ")
                && skip.reason.ends_with(" 秒待っても返りませんでした"),
            "{}",
            skip.reason
        );
    }

    #[test]
    fn a_fast_failure_does_not_wait_for_the_deadline() {
        let (result, took) = race(
            PATIENT,
            &[
                contender(
                    Gemini,
                    ms(0),
                    Err(FormatError::Server {
                        status: 503,
                        body: "overloaded".into(),
                    }),
                ),
                contender(Groq, ms(20), Ok("Q")),
            ],
        );
        assert_eq!(result.adopted, adopted(Groq, "Q"));
        assert!(
            took < PATIENT.preferred_wait,
            "落ちた社を待っている: {took:?}"
        );
        assert_eq!(
            result.skip,
            Some(Skip {
                kind: SkipKind::Failed,
                reason: "Gemini のサーバエラー (503)".to_string(),
            })
        );
    }

    /// 理由は優先順に全部残す。先頭は必ず 1 位 (小窓が最初の「:」で切る)。
    #[test]
    fn when_everyone_fails_every_reason_is_kept_in_priority_order() {
        let (result, _) = race(
            PATIENT,
            &[
                contender(Gemini, ms(40), Err(FormatError::Timeout)),
                contender(Groq, ms(0), Err(FormatError::Empty)),
                contender(
                    OpenRouter,
                    ms(20),
                    Err(FormatError::RateLimited("free".into())),
                ),
            ],
        );
        assert_eq!(result.adopted, None);
        let skip = result.skip.expect("理由");
        assert_eq!(skip.kind, SkipKind::Failed);
        // 直列の全滅と 1 文字も違わないこと (pipeline のテストと同じ文)。
        assert_eq!(
            skip.reason,
            "Gemini の応答がタイムアウトしました。控えのGroqも失敗: Groq の応答が空でした。\
             控えのOpenRouterも失敗: OpenRouter のレート制限に達しました"
        );
        assert!(skip
            .reason
            .split(':')
            .next()
            .is_some_and(|l| l.starts_with("Gemini")));
    }

    #[test]
    fn the_horizon_turns_silence_into_a_timeout() {
        let timing = Timing {
            preferred_wait: ms(50),
            horizon: ms(200),
        };
        let (result, took) = race(
            timing,
            &[
                contender(Gemini, SILENCE, Ok("遅い")),
                contender(Groq, SILENCE, Ok("遅い")),
            ],
        );
        assert_eq!(result.adopted, None);
        assert!(took >= timing.horizon && took < SILENCE, "{took:?}");
        let skip = result.skip.expect("理由");
        // 絶対期限まで待って返らないのは「遅い」ではなく「落ちた」。
        assert_eq!(skip.kind, SkipKind::Failed);
        assert_eq!(
            skip.reason,
            "Gemini の応答がタイムアウトしました。控えのGroqも失敗: \
             Groq の応答がタイムアウトしました"
        );
    }

    /// 1 位は遅いだけ、2 位は失敗、3 位を採用。種類は 1 位のもの。
    #[test]
    fn the_kind_describes_the_first_choice() {
        let (result, _) = race(
            IMPATIENT,
            &[
                contender(Gemini, SILENCE, Ok("遅い")),
                contender(Groq, ms(0), Err(FormatError::Empty)),
                contender(OpenRouter, ms(0), Ok("O")),
            ],
        );
        assert_eq!(result.adopted, adopted(OpenRouter, "O"));
        let skip = result.skip.expect("理由");
        assert_eq!(skip.kind, SkipKind::Slow);
        assert!(
            skip.reason
                .contains("。控えのGroqも失敗: Groq の応答が空でした"),
            "{}",
            skip.reason
        );
    }

    /// 整形器が panic しても、期限まで固まらず、発話も失われない。
    #[test]
    fn a_panicking_formatter_counts_as_a_failure() {
        struct Panics;
        impl TextFormatter for Panics {
            fn format(&self, _request: &FormatRequest<'_>) -> Result<String, FormatError> {
                panic!("テスト用の異常終了");
            }
        }
        let (result, took) = race(
            PATIENT,
            &[Contender {
                provider: Gemini,
                formatter: Arc::new(Panics),
            }],
        );
        assert_eq!(result.adopted, None);
        assert_eq!(result.skip.expect("理由").kind, SkipKind::Failed);
        assert!(
            took < PATIENT.preferred_wait,
            "期限まで待っている: {took:?}"
        );
    }

    /// 借用から所有型へ移しても、整形器が受け取る中身は変わらない。
    #[test]
    fn every_field_of_the_request_reaches_the_formatter() {
        #[derive(Default)]
        struct Spy(Mutex<Vec<String>>);
        impl TextFormatter for Spy {
            fn format(&self, r: &FormatRequest<'_>) -> Result<String, FormatError> {
                *self.0.lock().expect("ロック") = vec![
                    r.raw.to_string(),
                    r.dictionary[0].written.clone(),
                    r.style.unwrap_or_default().to_string(),
                    r.app.unwrap_or_default().to_string(),
                    r.context.unwrap_or_default().to_string(),
                    r.rules.unwrap_or_default().to_string(),
                ];
                Ok("整形後".to_string())
            }
        }
        let spy = Arc::new(Spy::default());
        let dictionary = crate::dictionary::parse_entries(&["nox-voice".to_string()]);
        let request = FormatRequest {
            raw: "生",
            dictionary: &dictionary,
            style: Some("文体"),
            app: Some("notepad.exe"),
            context: Some("画面"),
            rules: Some("共通ルール"),
        };
        let formatter: Arc<dyn TextFormatter> = spy.clone();
        let result = run(
            &[Contender {
                provider: Gemini,
                formatter,
            }],
            &request,
            PATIENT,
        );
        assert_eq!(result.adopted, adopted(Gemini, "整形後"));
        assert_eq!(
            *spy.0.lock().expect("ロック"),
            [
                "生",
                "nox-voice",
                "文体",
                "notepad.exe",
                "画面",
                "共通ルール"
            ]
        );
    }

    /// 履歴の印と、画面へ渡す serde の表記がずれないこと。
    #[test]
    fn the_stored_marks_match_the_serialized_names() {
        for kind in [SkipKind::Failed, SkipKind::Slow] {
            assert_eq!(serde_json::to_value(kind).expect("直列化"), kind.id());
        }
        for provider in [Gemini, Groq, OpenRouter] {
            assert_eq!(
                serde_json::to_value(provider).expect("直列化"),
                provider.id()
            );
        }
    }
}
