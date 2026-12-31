//! deep context — 画面の文脈を UI Automation で読む。
//!
//! 録音開始の瞬間に、フォーカスされている要素の周辺テキストを取得して
//! STT と整形へ渡す。「さっきまで書いていた文章」が分かると、固有名詞の
//! 表記や文体が揃いやすくなる。
//!
//! # 絶対に録音を止めない
//!
//! UIA は相手アプリのプロセスを跨いで問い合わせるため、**相手次第で
//! いくらでも遅くなる** (Electron 系はツリーを遅延生成するので初回が重い)。
//! そこで取得は使い捨てスレッドへ投げ、[`CAPTURE_TIMEOUT`] で見切る。
//! 間に合わなければ結果を捨てて空のコンテキストで続行する —
//! 文脈は「あれば嬉しい」ものであって、録音を遅らせてよい理由にはならない。
//!
//! 見切ったスレッドは裏で走り続けるが、書き込む先は自分のチャネルだけなので
//! 放置してよい (受信側が落ちれば送信は失敗し、スレッドは静かに終わる)。
//!
//! # プライバシー (design.md R1)
//!
//! 画面テキストはクラウド (Groq / Gemini) へ送られる。したがって:
//!
//! - **既定は無効**。設定で明示的に有効化したときだけ取得する。
//! - `IsPassword` の要素は読まない。
//! - 取得量は [`MAX_CONTEXT_CHARS`] で頭打ちにする。
//! - **履歴 DB には保存しない**。その場で使って捨てる。

use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use windows::core::Interface;
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CoUninitialize, CLSCTX_INPROC_SERVER,
    COINIT_MULTITHREADED,
};
use windows::Win32::UI::Accessibility::{
    CUIAutomation, IUIAutomation, IUIAutomationElement,
    IUIAutomationLegacyIAccessiblePattern, IUIAutomationTextPattern, IUIAutomationTextRange,
    IUIAutomationValuePattern, TextPatternRangeEndpoint_End, TextPatternRangeEndpoint_Start,
    TextUnit_Character, UIA_LegacyIAccessiblePatternId, UIA_TextPatternId, UIA_ValuePatternId,
};

/// 取得を見切る時間。これを超えたら空のコンテキストで続行する。
pub const CAPTURE_TIMEOUT: Duration = Duration::from_millis(300);

/// 画面テキストの上限。長すぎるとプロンプトを圧迫し、送る情報も増える。
pub const MAX_CONTEXT_CHARS: usize = 2_000;

/// 文書が上限より長いかを見分けるために、余分に頼む量 (UTF-16)。
///
/// 上限ちょうどで頼むと、「ちょうどで終わる文書」と「切れた文書」が同じに
/// 見える。しかもリッチエディットは絵文字の途中で切らず、切れているのに
/// 頼んだ量より短く返す (つないだ絵文字で 9 短い。2026-12-31 実測)。
const LENGTH_PROBE: usize = 64;

/// 取得した画面コンテキスト。
///
/// `Clone` は付けるが、**履歴には渡さないこと** (モジュール doc 参照)。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ScreenContext {
    /// フォーカス要素の周辺テキスト。
    pub text: String,
    /// どの経路で取れたか (ログと診断用)。
    pub source: ContextSource,
}

/// 取得経路。取れなかった理由も含む。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum ContextSource {
    /// 設定で無効。
    #[default]
    Disabled,
    /// `TextPattern` から取れた (エディタ・ブラウザの入力欄など)。
    TextPattern,
    /// `ValuePattern` から取れた (単純なテキストボックス)。
    ValuePattern,
    /// `LegacyIAccessible` (MSAA) から取れた。
    ///
    /// **UIA ネイティブの 2 経路が両方 0 を返す相手が実在する**ので必要。
    /// スパイクの実測 (2026-08-30): VSCode の `native-edit-context` は
    /// Text=68 / Value=0、Typeless.exe は Text=0 / Value=105。
    /// 片方だけ見ていると、相手によって「読めない」が起きる。
    Legacy,
    /// ローカル OCR (`Windows.Media.Ocr`) で画素から起こした。
    ///
    /// **UIA の経路ではない。** [`crate::screen`] の走査だけが使う。
    /// UIA で読めなかったウィンドウを、クラウドへ画像を送る前にもう一度
    /// 拾うための最後の砦で、成否の判定も専用
    /// ([`crate::screen::is_usable_ocr_text`]) — UIA の「読めた」を
    /// 緩めて画像を止めてしまうと、読めていないのに読めたことになる。
    Ocr,
    /// 要素名しか取れなかった。
    ElementName,
    /// フォーカス要素がパスワード欄だったので読まなかった。
    PasswordSkipped,
    /// 制限時間内に返ってこなかった。
    TimedOut,
    /// UIA が使えない・要素が無い等。
    Unavailable,
}

impl ContextSource {
    pub fn label(self) -> &'static str {
        match self {
            ContextSource::Disabled => "無効",
            ContextSource::TextPattern => "TextPattern",
            ContextSource::ValuePattern => "ValuePattern",
            ContextSource::Legacy => "LegacyIAccessible",
            ContextSource::Ocr => "ローカル OCR",
            ContextSource::ElementName => "要素名",
            ContextSource::PasswordSkipped => "パスワード欄のためスキップ",
            ContextSource::TimedOut => "タイムアウト",
            ContextSource::Unavailable => "取得不可",
        }
    }
}

impl ScreenContext {
    /// 取得できなかったときの空コンテキスト。
    pub fn empty(source: ContextSource) -> Self {
        Self {
            text: String::new(),
            source,
        }
    }

    pub fn is_empty(&self) -> bool {
        self.text.trim().is_empty()
    }

    /// プロンプトへ渡せる文字列 (空なら `None`)。
    pub fn as_prompt_text(&self) -> Option<&str> {
        let trimmed = self.text.trim();
        (!trimmed.is_empty()).then_some(trimmed)
    }
}

/// 前回の取得がまだ走っているか。
///
/// 打ち切った取得は裏で走り続ける。連続で録音されると、返ってこない相手に
/// 対してスレッドが積み上がっていく。**1 本だけ**に制限する。
static CAPTURE_IN_FLIGHT: AtomicBool = AtomicBool::new(false);

/// 画面コンテキストを取得する。**呼び出し側をブロックするのは最大
/// [`CAPTURE_TIMEOUT`] まで。**
///
/// `enabled` が false なら何もせず空を返す (UIA にも触れない)。
pub fn capture(enabled: bool) -> ScreenContext {
    if !enabled {
        return ScreenContext::empty(ContextSource::Disabled);
    }

    // 前回が終わっていないなら諦める。文脈が 1 回無いだけで、
    // 遅い相手にスレッドを積み上げるよりずっとよい。
    if CAPTURE_IN_FLIGHT.swap(true, Ordering::SeqCst) {
        log::info!("前回の画面コンテキスト取得が未完了のため今回はスキップします");
        return ScreenContext::empty(ContextSource::Unavailable);
    }

    let (tx, rx) = crossbeam_channel::bounded::<ScreenContext>(1);
    let spawned = std::thread::Builder::new()
        .name("nox-uia-context".to_string())
        .spawn(move || {
            // 受信側が既に見切っていれば送信は失敗する。それでよい。
            let result = capture_blocking();
            // 打ち切られていても、ここまで来たら次の取得を許可する。
            CAPTURE_IN_FLIGHT.store(false, Ordering::SeqCst);
            let _ = tx.send(result);
        });

    if let Err(e) = spawned {
        CAPTURE_IN_FLIGHT.store(false, Ordering::SeqCst);
        log::warn!("画面コンテキスト取得スレッドを起動できません: {e}");
        return ScreenContext::empty(ContextSource::Unavailable);
    }

    match rx.recv_timeout(CAPTURE_TIMEOUT) {
        Ok(context) => {
            log::debug!(
                "画面コンテキスト: {} ({} 文字)",
                context.source.label(),
                context.text.chars().count()
            );
            context
        }
        Err(_) => {
            // 遅い相手 (Electron 等) では珍しくない。録音は続ける。
            log::info!(
                "画面コンテキストの取得が {} ms を超えたので打ち切りました",
                CAPTURE_TIMEOUT.as_millis()
            );
            ScreenContext::empty(ContextSource::TimedOut)
        }
    }
}

/// UIA を実際に叩く。専用スレッドで呼ばれる前提。
fn capture_blocking() -> ScreenContext {
    // COM を MTA で初期化する。UIA オブジェクトはこのスレッドでしか使わない。
    // SAFETY: このスレッドで最初の初期化。対で CoUninitialize する。
    let com = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
    if com.is_err() {
        log::warn!("COM を初期化できません: {com:?}");
        return ScreenContext::empty(ContextSource::Unavailable);
    }

    let context = capture_with_uia();

    // SAFETY: 上の CoInitializeEx と対。
    unsafe { CoUninitialize() };
    context
}

fn capture_with_uia() -> ScreenContext {
    // SAFETY: COM は初期化済み。CLSID は UIA のもの。
    let automation: IUIAutomation =
        match unsafe { CoCreateInstance(&CUIAutomation, None, CLSCTX_INPROC_SERVER) } {
            Ok(a) => a,
            Err(e) => {
                log::warn!("UI Automation を生成できません: {e}");
                return ScreenContext::empty(ContextSource::Unavailable);
            }
        };

    // SAFETY: automation は有効。フォーカスが無ければ Err。
    let element: IUIAutomationElement = match unsafe { automation.GetFocusedElement() } {
        Ok(e) => e,
        Err(e) => {
            log::debug!("フォーカス要素を取得できません: {e}");
            return ScreenContext::empty(ContextSource::Unavailable);
        }
    };

    // パスワード欄は絶対に読まない。
    if must_not_read(&element) {
        log::info!("フォーカスがパスワード欄なので画面コンテキストは取得しません");
        return ScreenContext::empty(ContextSource::PasswordSkipped);
    }

    read_element(&element)
}

/// この要素を読んではいけないか (パスワード欄)。
///
/// **判定できない場合も「読まない」に倒す。** 判定不能なものを読むリスクは
/// 取らない。
///
/// [`crate::screen`] の走査からも呼ぶ。deep context だけがパスワードを
/// 避けて画面質問モードが素通し、では UI の約束 (「パスワード欄は
/// 読み取りません」) と実装が食い違う。**同じ判断を 2 か所に書かない**。
pub(crate) fn must_not_read(element: &IUIAutomationElement) -> bool {
    // SAFETY: element は有効。取得できなければ判定不能。
    match unsafe { element.CurrentIsPassword() } {
        Ok(is_password) => is_password.as_bool(),
        Err(e) => {
            log::debug!("IsPassword を判定できないため読み取りを見送ります: {e}");
            true
        }
    }
}

/// 切り詰めるときにどちらの端を残すか。
///
/// deep context は**末尾**を残す — 今書いている話題に近いから。長い文書では
/// 「末尾」をキャレットの位置で決める ([`text_before_caret`])。
/// [`crate::screen`] の画面質問は**先頭**を残す —
/// 画面は上から読むもので、一覧の先頭が消えたら「一覧を出して」の答えに
/// ならない。**用途で逆向きになる**ので、読み取り関数を共有するなら
/// 引数で受けるほかない (定数を 2 つ置いて片方が腐るのを避ける)。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Keep {
    Head,
    Tail,
}

/// 要素からテキストを読む (deep context 用。上限 [`MAX_CONTEXT_CHARS`]、末尾を残す)。
pub(crate) fn read_element(element: &IUIAutomationElement) -> ScreenContext {
    read_element_capped(element, MAX_CONTEXT_CHARS, Keep::Tail)
}

/// 要素からテキストを読む。対応パターンを上から順に試す。
///
/// 診断テストからも、[`crate::screen`] のモニタ単位の走査からも同じ経路を
/// 通せるよう切り出してある。**読み方を 2 か所に書かない**
/// (design.md「同じ判断を 2 箇所で書いたら、片方は必ず更新から取り残される」)。
///
/// `cap` と `keep` を呼び出し側から受けるのは、共有しているのが
/// 「どの経路をどの順に試すか」であって「どれだけ持ち帰るか」ではないため。
/// 画面質問モードは 1 ウィンドウあたり [`crate::screen::MAX_TEXT_PER_WINDOW`]
/// まで持ち帰る — ここを deep context の上限に固定していたころは、
/// **Chrome の記事本文が 2,000 字で切られたうえ末尾だけが残っていた**。
pub(crate) fn read_element_capped(
    element: &IUIAutomationElement,
    cap: usize,
    keep: Keep,
) -> ScreenContext {
    let request = match keep {
        Keep::Head => cap,
        Keep::Tail => cap.saturating_add(LENGTH_PROBE),
    };
    if let Some((text, source)) = read_body(element, request) {
        // `TextPattern` の本文が上限を超えて返ってきたら、上限より長い文書。
        // 返るのは**先頭**からなので、`trim_to` で末尾を残しても先頭側しか
        // 残らない。キャレットの手前を読み直す。上限までなら全文が取れている。
        // 数えるのは UTF-16。絵文字の多い文書は、上限より文字数が少なくても
        // 読み直す側に入る。
        let cut_at_head = keep == Keep::Tail
            && source == ContextSource::TextPattern
            && text.encode_utf16().count() > cap;
        let text = if !cut_at_head {
            trim_to(&text, cap, keep)
        } else if let Some(near_caret) = text_before_caret(element, cap) {
            trim_to(&near_caret, cap, Keep::Tail)
        } else {
            trim_to(&text, cap, Keep::Head)
        };
        return ScreenContext { text, source };
    }
    if let Some(text) = text_from_name(element) {
        return ScreenContext {
            text: trim_to(&text, cap, keep),
            source: ContextSource::ElementName,
        };
    }
    ScreenContext::empty(ContextSource::Unavailable)
}

/// **本文の経路だけ**を上から順に試す (`Name` は含まない)。切り詰めもしない。
///
/// # `Name` を含めない理由
///
/// `Name` に返ってくるのは**ラベルであって内容ではない**。スパイクの実測
/// (2026-08-30) では、空の Wikipedia 検索欄が Text=13 / Name=13 を返した —
/// 中身は 0 文字なのに「13 文字読めた」ように見える。
/// [`crate::learn`] はこの値を差分の基準にするので、ラベルが混ざると
/// **「ユーザーが書き換えた」を毎回誤検知する**。読み取り経路を分ける
/// のはそのため。deep context 側は最後の手段として `Name` も使うので、
/// [`read_element`] がこの関数の外側でそれを足す。
///
/// `cap` は相手アプリに作らせる文字列の上限。**呼び出し側が用途に合わせて
/// 決める** — 差分計算は文脈より長い本文を要る (途中で切ると、切れ目の
/// あとを全部「消された」と読んでしまう)。
pub(crate) fn read_body(
    element: &IUIAutomationElement,
    cap: usize,
) -> Option<(String, ContextSource)> {
    if let Some(text) = text_from_text_pattern(element, cap) {
        return Some((text, ContextSource::TextPattern));
    }
    if let Some(text) = text_from_value_pattern(element) {
        return Some((text, ContextSource::ValuePattern));
    }
    if let Some(text) = text_from_legacy(element) {
        return Some((text, ContextSource::Legacy));
    }
    None
}

fn text_pattern(element: &IUIAutomationElement) -> Option<IUIAutomationTextPattern> {
    // SAFETY: element は有効。パターン非対応なら Err か NULL。
    let pattern = unsafe { element.GetCurrentPattern(UIA_TextPatternId) }.ok()?;
    pattern.cast().ok()
}

/// 範囲のテキスト。空白だけなら `None`。
///
/// **`cap` は範囲の始めから数える** (Edge・.NET・リッチエディットで実測、
/// 2026-12-31)。長い範囲に渡すと、残るのは先頭側になる。
fn range_text(range: &IUIAutomationTextRange, cap: usize) -> Option<String> {
    // SAFETY: range は有効。
    let text = unsafe { range.GetText(cap.min(i32::MAX as usize) as i32) }.ok()?;
    let text = text.to_string();
    (!text.trim().is_empty()).then_some(text)
}

/// `TextPattern` から文書テキストを取る。エディタやブラウザの入力欄向け。
///
/// 上限を渡すのは、相手に大量のテキストを作らせないため。**長い文書では
/// 先頭の `cap` 文字だけ**が返る ([`range_text`])。
fn text_from_text_pattern(element: &IUIAutomationElement, cap: usize) -> Option<String> {
    let pattern = text_pattern(element)?;
    // SAFETY: pattern は有効。
    let range = unsafe { pattern.DocumentRange() }.ok()?;
    range_text(&range, cap)
}

/// キャレットの手前 `cap` 文字を取る。上限で切れる長い文書向け。
///
/// 範囲を選択しているときは、その**終わり**から数える (選択した文章も入る)。
/// キャレットを教えてくれない相手では、文書の末尾から数える。
///
/// `None` になるのは、手前に文章が無いとき (キャレットが文書の先頭) と、
/// 相手が範囲の操作に応じないとき。呼び出し側は、読めている先頭を使う。
fn text_before_caret(element: &IUIAutomationElement, cap: usize) -> Option<String> {
    let pattern = text_pattern(element)?;
    // SAFETY: pattern は有効。
    let document = unsafe { pattern.DocumentRange() }.ok()?;
    text_before(&document, caret_range(&pattern).as_ref(), cap)
}

/// `document` の中で、`caret` の終わりから手前へ `cap` 文字を取る。
///
/// # `document` の外へは出ない
///
/// Chromium 系の範囲は要素の中に閉じず、**ページ全体の上を動く**。端を
/// 止めないと、フォーカスのある欄より手前の文章や、別の入力欄の値まで読む
/// (Edge で実測、2026-12-31)。それらは [`must_not_read`] の判定を通っていない。
/// 欄の中にいると確かめられなければ、読まずに `None` を返す。
///
/// # 文書の先頭からキャレットまでを丸ごと読まない理由
///
/// 1 文字ずつ戻るぶん短い文書では遅いが、文書の長さで時間が伸びにくい。
/// 実測は design.md の「deep context」の節。
fn text_before(
    document: &IUIAutomationTextRange,
    caret: Option<&IUIAutomationTextRange>,
    cap: usize,
) -> Option<String> {
    let back = i32::try_from(cap).ok()?.checked_neg()?;
    // 別の欄に残っている選択は、この欄のキャレットではない。
    let anchor = match caret {
        Some(caret) if ends_inside(caret, document)? => caret,
        _ => document,
    };
    // SAFETY: どの範囲も、同じ要素の同じパターンから取ったもの。
    let range = unsafe {
        let range = anchor.Clone().ok()?;
        // 終わりの 1 点に畳んでから、始めの端だけを手前へ動かす。
        range
            .MoveEndpointByRange(
                TextPatternRangeEndpoint_Start,
                anchor,
                TextPatternRangeEndpoint_End,
            )
            .ok()?;
        range
            .MoveEndpointByUnit(TextPatternRangeEndpoint_Start, TextUnit_Character, back)
            .ok()?;
        let overshoot = range
            .CompareEndpoints(
                TextPatternRangeEndpoint_Start,
                document,
                TextPatternRangeEndpoint_Start,
            )
            .ok()?;
        if overshoot < 0 {
            range
                .MoveEndpointByRange(
                    TextPatternRangeEndpoint_Start,
                    document,
                    TextPatternRangeEndpoint_Start,
                )
                .ok()?;
        }
        range
    };
    // 動かす単位の「1 文字」は、改行や絵文字では UTF-16 で 2 つ以上になる
    // (Edge は、つないだ家族の絵文字の 11 を 1 文字と数える。実測)。ここで
    // `cap` を渡すと、いちばん欲しい**キャレット側**が切れるので余裕を
    // 持たせ、最後の切り詰めは [`trim_to`] に任せる。
    range_text(&range, cap.saturating_mul(16))
}

/// `caret` の終わりが `document` の中 (両端を含む) にあるか。
/// 相手が比べさせてくれなければ `None`。
fn ends_inside(
    caret: &IUIAutomationTextRange,
    document: &IUIAutomationTextRange,
) -> Option<bool> {
    // SAFETY: どちらも、同じ要素の同じパターンから取った範囲。
    unsafe {
        let from_start = caret
            .CompareEndpoints(
                TextPatternRangeEndpoint_End,
                document,
                TextPatternRangeEndpoint_Start,
            )
            .ok()?;
        let from_end = caret
            .CompareEndpoints(
                TextPatternRangeEndpoint_End,
                document,
                TextPatternRangeEndpoint_End,
            )
            .ok()?;
        Some(from_start >= 0 && from_end <= 0)
    }
}

/// 選択範囲 (何も選んでいなければキャレットの 1 点)。取れなければ `None`。
fn caret_range(pattern: &IUIAutomationTextPattern) -> Option<IUIAutomationTextRange> {
    // SAFETY: pattern は有効。キャレットの無い相手は Err か空の配列を返す。
    unsafe {
        let ranges = pattern.GetSelection().ok()?;
        if ranges.Length().ok()? < 1 {
            return None;
        }
        ranges.GetElement(0).ok()
    }
}

/// `ValuePattern` から値を取る。単純なテキストボックス向け。
fn text_from_value_pattern(element: &IUIAutomationElement) -> Option<String> {
    // SAFETY: element は有効。
    let pattern = unsafe { element.GetCurrentPattern(UIA_ValuePatternId) }.ok()?;
    let pattern: IUIAutomationValuePattern = pattern.cast().ok()?;
    // SAFETY: pattern は有効。
    let value = unsafe { pattern.CurrentValue() }.ok()?;
    let value = value.to_string();
    (!value.trim().is_empty()).then_some(value)
}

/// `LegacyIAccessible` (MSAA) の値を取る。UIA ネイティブが無い相手の保険。
///
/// **3 経路目を省いてはいけない** ([`ContextSource::Legacy`] の doc に実測)。
fn text_from_legacy(element: &IUIAutomationElement) -> Option<String> {
    // SAFETY: element は有効。
    let pattern = unsafe { element.GetCurrentPattern(UIA_LegacyIAccessiblePatternId) }.ok()?;
    let pattern: IUIAutomationLegacyIAccessiblePattern = pattern.cast().ok()?;
    // SAFETY: pattern は有効。
    let value = unsafe { pattern.CurrentValue() }.ok()?;
    let value = value.to_string();
    (!value.trim().is_empty()).then_some(value)
}

/// 最後の手段として要素名を使う。
fn text_from_name(element: &IUIAutomationElement) -> Option<String> {
    // SAFETY: element は有効。
    let name = unsafe { element.CurrentName() }.ok()?;
    let name = name.to_string();
    (!name.trim().is_empty()).then_some(name)
}

/// `cap` 文字まで切り詰め、`\r` を落として前後の空白を削る (純関数)。
///
/// **どちらの端を残すかは呼び出し側が決める** ([`Keep`])。
pub(crate) fn trim_to(text: &str, cap: usize, keep: Keep) -> String {
    let normalized = text.replace('\r', "");
    let count = normalized.chars().count();
    if count <= cap {
        return normalized.trim().to_string();
    }
    let skip = match keep {
        Keep::Head => 0,
        Keep::Tail => count - cap,
    };
    normalized
        .chars()
        .skip(skip)
        .take(cap)
        .collect::<String>()
        .trim()
        .to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::Win32::System::Com::SAFEARRAY;
    use windows::Win32::System::Variant::VARIANT;
    use windows::Win32::UI::Accessibility::{
        IUIAutomationElementArray, IUIAutomationTextRange_Impl, TextPatternRangeEndpoint, TextUnit,
        UIA_TEXTATTRIBUTE_ID,
    };

    #[test]
    fn disabled_capture_touches_nothing() {
        let context = capture(false);
        assert_eq!(context.source, ContextSource::Disabled);
        assert!(context.is_empty());
        assert_eq!(context.as_prompt_text(), None);
    }

    #[test]
    fn a_second_capture_is_skipped_while_one_is_in_flight() {
        // 遅い相手でスレッドが積み上がらないこと。
        CAPTURE_IN_FLIGHT.store(true, Ordering::SeqCst);
        let context = capture(true);
        assert_eq!(context.source, ContextSource::Unavailable);
        assert!(context.is_empty());
        CAPTURE_IN_FLIGHT.store(false, Ordering::SeqCst);
    }

    #[test]
    fn trimming_keeps_the_tail() {
        // キャレット付近 = 末尾。頭を捨てて末尾を残す。
        let text: String = (0..MAX_CONTEXT_CHARS + 500).map(|_| 'あ').collect();
        let trimmed = trim_to(&text, MAX_CONTEXT_CHARS, Keep::Tail);
        assert_eq!(trimmed.chars().count(), MAX_CONTEXT_CHARS);

        let tail = format!("{}末尾の目印", "あ".repeat(MAX_CONTEXT_CHARS));
        assert!(trim_to(&tail, MAX_CONTEXT_CHARS, Keep::Tail).ends_with("末尾の目印"));
    }

    #[test]
    fn trimming_can_keep_the_head_instead() {
        // 画面質問モードはこちら。一覧の先頭が消えると
        // 「一覧を出して」の答えにならない。
        let text = format!("先頭の目印{}", "あ".repeat(500));
        let head = trim_to(&text, 10, Keep::Head);
        assert_eq!(head.chars().count(), 10);
        assert!(head.starts_with("先頭の目印"));
        // 同じ入力でも Tail なら末尾が残る。向きが引数で効いていること。
        assert!(!trim_to(&text, 10, Keep::Tail).starts_with("先頭の目印"));
    }

    #[test]
    fn trimming_respects_the_caller_s_cap() {
        // 上限を呼び出し側から受けていないと、画面質問モードの本文が
        // deep context の 2,000 字で黙って切られる。
        let text = "あ".repeat(3_000);
        assert_eq!(trim_to(&text, 3_000, Keep::Head).chars().count(), 3_000);
        assert_eq!(trim_to(&text, 100, Keep::Head).chars().count(), 100);
    }

    #[test]
    fn short_text_is_returned_as_is() {
        assert_eq!(trim_to("  短い文章  ", MAX_CONTEXT_CHARS, Keep::Tail), "短い文章");
    }

    #[test]
    fn carriage_returns_are_normalized() {
        assert_eq!(
            trim_to("一行目\r\n二行目", MAX_CONTEXT_CHARS, Keep::Tail),
            "一行目\n二行目"
        );
    }

    #[test]
    fn whitespace_only_context_counts_as_empty() {
        let context = ScreenContext {
            text: "  \n\t ".to_string(),
            source: ContextSource::TextPattern,
        };
        assert!(context.is_empty());
        assert_eq!(context.as_prompt_text(), None);
    }

    #[test]
    fn prompt_text_is_trimmed() {
        let context = ScreenContext {
            text: "  本文  ".to_string(),
            source: ContextSource::TextPattern,
        };
        assert_eq!(context.as_prompt_text(), Some("本文"));
    }

    #[test]
    fn every_source_has_a_label() {
        for source in [
            ContextSource::Disabled,
            ContextSource::TextPattern,
            ContextSource::ValuePattern,
            ContextSource::Legacy,
            ContextSource::Ocr,
            ContextSource::ElementName,
            ContextSource::PasswordSkipped,
            ContextSource::TimedOut,
            ContextSource::Unavailable,
        ] {
            assert!(!source.label().is_empty(), "{source:?}");
        }
    }

    // --- 長い文書でどこを読むか (本物の入力欄に UIA で問い合わせる) ---

    /// 画面に出さない、複数行の入力欄 (Windows 同梱のリッチエディット)。
    ///
    /// ただの `EDIT` は使えない。UIA から `TextPattern` が取れず、値も先頭の
    /// 4,096 文字で切れる (2026-12-31 実測)。
    ///
    /// **専用スレッドで作り、そこでメッセージを回し続ける。** UIA は窓を
    /// 作ったスレッドへ問い合わせるので、テストのスレッドで作って読むと、
    /// 応える側がいないまま待ち続ける。
    struct EditBox {
        hwnd: isize,
        thread_id: u32,
        thread: Option<std::thread::JoinHandle<()>>,
        /// 同時に開くのは 1 つだけ ([`EDIT_BOX`])。
        _turn: std::sync::MutexGuard<'static, ()>,
    }

    /// 入力欄を使うテストの順番待ち。
    ///
    /// 1 つのプロセスの中で、入力欄をいくつも同時に立てて UIA で読むと、
    /// `ElementFromHandle` がときどき E_FAIL を返す (2026-12-31 実測)。
    static EDIT_BOX: std::sync::Mutex<()> = std::sync::Mutex::new(());

    impl EditBox {
        /// `selection` は UTF-16 で数えた (始め, 終わり)。同じ値ならキャレット。
        fn open(text: &str, selection: (usize, usize)) -> Self {
            use windows::core::{w, PCWSTR};
            use windows::Win32::Foundation::{LPARAM, WPARAM};
            use windows::Win32::System::LibraryLoader::LoadLibraryW;
            use windows::Win32::System::Threading::GetCurrentThreadId;
            use windows::Win32::UI::WindowsAndMessaging::{
                CreateWindowExW, DestroyWindow, DispatchMessageW, GetMessageW, SendMessageW,
                ES_MULTILINE, MSG, WINDOW_EX_STYLE, WINDOW_STYLE, WS_OVERLAPPED,
            };
            /// 選択範囲を決めるメッセージ (winuser.h)。
            const EM_SETSEL: u32 = 0x00B1;

            // 前のテストが落ちていても、順番待ちとしては使える。
            let turn = EDIT_BOX.lock().unwrap_or_else(|e| e.into_inner());
            let text: Vec<u16> = text.encode_utf16().chain(Some(0)).collect();
            let (tx, rx) = crossbeam_channel::bounded(1);
            let thread = std::thread::spawn(move || {
                // SAFETY: Windows 同梱のクラスで作る自前の窓。text は 0 で終わり、
                // 呼び出しの間は生きている。窓はこのスレッドで壊す。
                unsafe {
                    // 読み込むと、クラス `RICHEDIT50W` が登録される。
                    LoadLibraryW(w!("msftedit.dll")).expect("msftedit.dll を読めない");
                    let hwnd = CreateWindowExW(
                        WINDOW_EX_STYLE::default(),
                        w!("RICHEDIT50W"),
                        PCWSTR(text.as_ptr()),
                        WS_OVERLAPPED | WINDOW_STYLE(ES_MULTILINE as u32),
                        0,
                        0,
                        400,
                        300,
                        None,
                        None,
                        None,
                        None,
                    )
                    .expect("入力欄を作れない");
                    SendMessageW(
                        hwnd,
                        EM_SETSEL,
                        Some(WPARAM(selection.0)),
                        Some(LPARAM(selection.1 as isize)),
                    );
                    tx.send((hwnd.0 as isize, GetCurrentThreadId()))
                        .expect("窓の番号を渡せない");
                    let mut msg = MSG::default();
                    // WM_QUIT で 0、失敗で -1。
                    while GetMessageW(&mut msg, None, 0, 0).0 > 0 {
                        DispatchMessageW(&msg);
                    }
                    let _ = DestroyWindow(hwnd);
                }
            });
            let (hwnd, thread_id) = rx
                .recv_timeout(Duration::from_secs(10))
                .expect("入力欄が立ち上がらない");
            Self {
                hwnd,
                thread_id,
                thread: Some(thread),
                _turn: turn,
            }
        }

        /// deep context と同じ関数で読む。
        fn read(&self, cap: usize, keep: Keep) -> ScreenContext {
            use windows::Win32::Foundation::HWND;

            // SAFETY: このスレッドで COM を初期化し、UIA の物を手放してから戻す。
            unsafe {
                let com = CoInitializeEx(None, COINIT_MULTITHREADED);
                assert!(com.is_ok(), "COM を初期化できない: {com:?}");
                let context = {
                    let automation: IUIAutomation =
                        CoCreateInstance(&CUIAutomation, None, CLSCTX_INPROC_SERVER)
                            .expect("UIA を生成できる");
                    let element = automation
                        .ElementFromHandle(HWND(self.hwnd as *mut _))
                        .expect("入力欄の要素を取れる");
                    read_element_capped(&element, cap, keep)
                };
                CoUninitialize();
                context
            }
        }
    }

    impl Drop for EditBox {
        fn drop(&mut self) {
            use windows::Win32::Foundation::{LPARAM, WPARAM};
            use windows::Win32::UI::WindowsAndMessaging::{PostThreadMessageW, WM_QUIT};
            // SAFETY: 自分で立てたスレッドへ終わりを知らせるだけ。
            unsafe {
                let _ = PostThreadMessageW(self.thread_id, WM_QUIT, WPARAM(0), LPARAM(0));
            }
            if let Some(thread) = self.thread.take() {
                let _ = thread.join();
            }
        }
    }

    /// 上限よりずっと長い文書。`(全文, 「途中の目印」の直後の位置)`。
    fn long_document() -> (String, usize) {
        let filler = "あいうえお。".repeat(500);
        let before = format!("先頭の目印{filler}途中の目印");
        let caret = before.encode_utf16().count();
        (format!("{before}{filler}末尾の目印"), caret)
    }

    #[test]
    fn a_long_document_is_read_just_before_the_caret() {
        // 上限つきの読み取りは文書の先頭から数える。それを末尾として扱うと、
        // 長い文書では何十画面も前の文章を文脈として渡してしまう。
        let (text, caret) = long_document();
        let context =
            EditBox::open(&text, (caret, caret)).read(MAX_CONTEXT_CHARS, Keep::Tail);
        assert_eq!(context.source, ContextSource::TextPattern);
        assert!(context.text.ends_with("途中の目印"), "キャレットの手前で終わる");
        assert!(!context.text.contains("先頭の目印"));
        assert!(!context.text.contains("末尾の目印"));
        // 手前の文章を上限まで使えていること。
        assert_eq!(context.text.chars().count(), MAX_CONTEXT_CHARS);
    }

    #[test]
    fn a_long_document_is_read_to_its_end_when_the_caret_is_there() {
        // いちばん多い使い方 (文書の最後に書き足す)。
        let (text, _) = long_document();
        let end = text.encode_utf16().count();
        let context = EditBox::open(&text, (end, end)).read(MAX_CONTEXT_CHARS, Keep::Tail);
        assert!(context.text.ends_with("末尾の目印"));
    }

    #[test]
    fn a_selection_in_a_long_document_is_part_of_the_context() {
        // 選んだ文章を言い直すとき、その文章が手がかりから抜けないこと。
        let (text, caret) = long_document();
        let start = caret - "途中の目印".encode_utf16().count();
        let context =
            EditBox::open(&text, (start, caret)).read(MAX_CONTEXT_CHARS, Keep::Tail);
        assert!(context.text.ends_with("途中の目印"));
    }

    #[test]
    fn the_head_is_used_when_nothing_precedes_the_caret() {
        let (text, _) = long_document();
        let context = EditBox::open(&text, (0, 0)).read(MAX_CONTEXT_CHARS, Keep::Tail);
        assert!(context.text.starts_with("先頭の目印"));
    }

    #[test]
    fn wide_characters_do_not_push_out_the_text_at_the_caret() {
        // 絵文字は UTF-16 で 2 つ。読み取りの上限をそのまま渡すと、
        // キャレット側が切れる。
        let before = format!("{}直前の目印", "😀".repeat(1_500));
        let caret = before.encode_utf16().count();
        let text = format!("{before}{}", "あ".repeat(1_500));
        let context = EditBox::open(&text, (caret, caret)).read(1_000, Keep::Tail);
        assert!(context.text.ends_with("直前の目印"));
        assert!(context.text.chars().count() <= 1_000);
    }

    #[test]
    fn an_emoji_at_the_limit_does_not_hide_that_the_document_is_longer() {
        // リッチエディットは絵文字の途中で切らないので、上限で切れた文書でも
        // 頼んだ量より短く返る。長さだけで「全文が取れた」と読まないこと。
        for emoji in ["😀", "👨\u{200d}👩\u{200d}👧\u{200d}👦"] {
            for shift in 0..3 {
                let before = format!("{}{}直前の目印", "H".repeat(shift), emoji.repeat(3_000));
                let caret = before.encode_utf16().count();
                let text = format!("{before}{}", "あ".repeat(500));
                let context =
                    EditBox::open(&text, (caret, caret)).read(MAX_CONTEXT_CHARS, Keep::Tail);
                assert!(
                    context.text.ends_with("直前の目印"),
                    "{emoji} を {shift} 文字ずらした文書"
                );
            }
        }
    }

    #[test]
    fn a_document_of_exactly_the_limit_is_read_whole() {
        let text = format!("先頭{}末尾", "あ".repeat(MAX_CONTEXT_CHARS - 4));
        let context = EditBox::open(&text, (1_000, 1_000)).read(MAX_CONTEXT_CHARS, Keep::Tail);
        assert_eq!(context.text, text);
    }

    #[test]
    fn a_short_document_is_read_whole_wherever_the_caret_is() {
        let text = "前の文章。後の文章。";
        let caret = "前の文章。".encode_utf16().count();
        let context =
            EditBox::open(text, (caret, caret)).read(MAX_CONTEXT_CHARS, Keep::Tail);
        assert_eq!(context.text, text);
    }

    #[test]
    fn keeping_the_head_ignores_the_caret() {
        // 画面質問は一覧の先頭が要る。キャレットに引きずられないこと。
        let (text, caret) = long_document();
        let context =
            EditBox::open(&text, (caret, caret)).read(MAX_CONTEXT_CHARS, Keep::Head);
        assert!(context.text.starts_with("先頭の目印"));
    }

    // --- 欄の外を読まないこと (Chromium 系のまねをする偽の範囲) ---

    /// ページ全体の上を動く範囲。**欄の端では止まらない。**
    ///
    /// リッチエディットは窓の全体が 1 つの文書なので、欄の外が無く、
    /// 「外へ出ない」を確かめられない。
    #[windows::core::implement(IUIAutomationTextRange)]
    struct PageRange {
        page: std::rc::Rc<Vec<char>>,
        start: std::cell::Cell<usize>,
        end: std::cell::Cell<usize>,
        quirks: Quirks,
    }

    /// 相手ごとの違い。
    #[derive(Clone, Copy)]
    struct Quirks {
        /// 端を比べさせてくれるか。
        comparable: bool,
        /// 動かす単位の「1 文字」が、テキストの何文字にあたるか。
        unit: usize,
    }

    const ORDINARY: Quirks = Quirks {
        comparable: true,
        unit: 1,
    };

    impl PageRange {
        fn at(&self, endpoint: TextPatternRangeEndpoint) -> &std::cell::Cell<usize> {
            if endpoint == TextPatternRangeEndpoint_Start {
                &self.start
            } else {
                &self.end
            }
        }
    }

    /// 相手の範囲の、端の位置。
    fn position(
        range: windows::core::Ref<IUIAutomationTextRange>,
        endpoint: TextPatternRangeEndpoint,
    ) -> windows::core::Result<usize> {
        Ok(range
            .ok()?
            .cast_object_ref::<PageRange>()?
            .at(endpoint)
            .get())
    }

    fn unused<T>() -> windows::core::Result<T> {
        Err(windows::Win32::Foundation::E_NOTIMPL.into())
    }

    impl IUIAutomationTextRange_Impl for PageRange_Impl {
        fn Clone(&self) -> windows::core::Result<IUIAutomationTextRange> {
            Ok(PageRange {
                page: self.page.clone(),
                start: self.start.clone(),
                end: self.end.clone(),
                quirks: self.quirks,
            }
            .into())
        }
        fn CompareEndpoints(
            &self,
            endpoint: TextPatternRangeEndpoint,
            other: windows::core::Ref<IUIAutomationTextRange>,
            other_endpoint: TextPatternRangeEndpoint,
        ) -> windows::core::Result<i32> {
            if !self.quirks.comparable {
                return unused();
            }
            Ok(self.at(endpoint).get() as i32 - position(other, other_endpoint)? as i32)
        }
        fn GetText(&self, max: i32) -> windows::core::Result<windows::core::BSTR> {
            // 端が逆さまなら空。ここで panic すると、テストの失敗ではなく
            // プロセスごとの異常終了になる (COM の境目を越えられない)。
            let text: String = self
                .page
                .get(self.start.get()..self.end.get())
                .unwrap_or_default()
                .iter()
                .take(max as usize)
                .collect();
            Ok(text.into())
        }
        fn MoveEndpointByUnit(
            &self,
            endpoint: TextPatternRangeEndpoint,
            _unit: TextUnit,
            count: i32,
        ) -> windows::core::Result<i32> {
            let from = self.at(endpoint).get();
            let to = from
                .saturating_add_signed(count as isize * self.quirks.unit as isize)
                .min(self.page.len());
            self.at(endpoint).set(to);
            Ok(count)
        }
        fn MoveEndpointByRange(
            &self,
            endpoint: TextPatternRangeEndpoint,
            other: windows::core::Ref<IUIAutomationTextRange>,
            other_endpoint: TextPatternRangeEndpoint,
        ) -> windows::core::Result<()> {
            self.at(endpoint).set(position(other, other_endpoint)?);
            Ok(())
        }

        // 読み取りが使わない操作。
        fn Compare(
            &self,
            _: windows::core::Ref<IUIAutomationTextRange>,
        ) -> windows::core::Result<windows::core::BOOL> {
            unused()
        }
        fn ExpandToEnclosingUnit(&self, _: TextUnit) -> windows::core::Result<()> {
            unused()
        }
        fn FindAttribute(
            &self,
            _: UIA_TEXTATTRIBUTE_ID,
            _: &VARIANT,
            _: windows::core::BOOL,
        ) -> windows::core::Result<IUIAutomationTextRange> {
            unused()
        }
        fn FindText(
            &self,
            _: &windows::core::BSTR,
            _: windows::core::BOOL,
            _: windows::core::BOOL,
        ) -> windows::core::Result<IUIAutomationTextRange> {
            unused()
        }
        fn GetAttributeValue(&self, _: UIA_TEXTATTRIBUTE_ID) -> windows::core::Result<VARIANT> {
            unused()
        }
        fn GetBoundingRectangles(&self) -> windows::core::Result<*mut SAFEARRAY> {
            unused()
        }
        fn GetEnclosingElement(&self) -> windows::core::Result<IUIAutomationElement> {
            unused()
        }
        fn Move(&self, _: TextUnit, _: i32) -> windows::core::Result<i32> {
            unused()
        }
        fn Select(&self) -> windows::core::Result<()> {
            unused()
        }
        fn AddToSelection(&self) -> windows::core::Result<()> {
            unused()
        }
        fn RemoveFromSelection(&self) -> windows::core::Result<()> {
            unused()
        }
        fn ScrollIntoView(&self, _: windows::core::BOOL) -> windows::core::Result<()> {
            unused()
        }
        fn GetChildren(&self) -> windows::core::Result<IUIAutomationElementArray> {
            unused()
        }
    }

    /// ページの中の欄を、`caret` にキャレットがあるものとして読む。
    /// `None` は、キャレットを教えてくれない相手。
    /// 位置はどれもページの先頭から数える。
    fn read_field(
        page: &str,
        field: std::ops::Range<usize>,
        caret: Option<usize>,
        quirks: Quirks,
    ) -> Option<String> {
        let page = std::rc::Rc::new(page.chars().collect::<Vec<_>>());
        let range = |start: usize, end: usize| -> IUIAutomationTextRange {
            PageRange {
                page: page.clone(),
                start: start.into(),
                end: end.into(),
                quirks,
            }
            .into()
        };
        text_before(
            &range(field.start, field.end),
            caret.map(|at| range(at, at)).as_ref(),
            10,
        )
    }

    /// 上限 (10 文字) より長い文章が、欄の前後にあるページ。
    const PAGE: &str = "欄より前にある、別の文章。0123456789abcdefghij欄より後ろの文章。";

    fn field_in_page() -> std::ops::Range<usize> {
        let start = PAGE.chars().position(|c| c == '0').expect("欄の始まり");
        start..start + 20
    }

    #[test]
    fn text_before_the_focused_field_is_never_read() {
        // 別の欄の値や、`must_not_read` を通っていない欄が混ざる所。
        let field = field_in_page();
        let read = |caret| read_field(PAGE, field.clone(), Some(field.start + caret), ORDINARY);
        assert_eq!(read(0), None, "手前に何も無い");
        assert_eq!(read(3).as_deref(), Some("012"));
        assert_eq!(read(10).as_deref(), Some("0123456789"));
        assert_eq!(read(15).as_deref(), Some("56789abcde"));
        assert_eq!(read(20).as_deref(), Some("abcdefghij"));
    }

    #[test]
    fn a_caret_outside_the_focused_field_is_ignored() {
        // 選択が別の所に残っていても、読むのはフォーカスのある欄だけ。
        let field = field_in_page();
        for caret in [0, field.start - 1, field.end + 1, PAGE.chars().count()] {
            assert_eq!(
                read_field(PAGE, field.clone(), Some(caret), ORDINARY).as_deref(),
                Some("abcdefghij"),
                "キャレットがページの {caret} 文字目"
            );
        }
    }

    #[test]
    fn nothing_is_read_when_the_edge_of_the_field_is_unknown() {
        let field = field_in_page();
        let quirks = Quirks {
            comparable: false,
            ..ORDINARY
        };
        for caret in [Some(field.start + 3), None] {
            assert_eq!(read_field(PAGE, field.clone(), caret, quirks), None, "{caret:?}");
        }
    }

    #[test]
    fn a_field_without_a_caret_is_read_from_its_end() {
        let field = field_in_page();
        assert_eq!(
            read_field(PAGE, field.clone(), None, ORDINARY).as_deref(),
            Some("abcdefghij")
        );
        // 上限より短い欄でも、手前の文章までは戻らない。
        assert_eq!(
            read_field(PAGE, field.start..field.start + 4, None, ORDINARY).as_deref(),
            Some("0123")
        );
    }

    #[test]
    fn long_units_do_not_push_out_the_text_at_the_caret() {
        // つないだ絵文字を 1 文字と数える相手。戻った分を全部受け取らないと、
        // キャレット側から切れる。切り詰めは後の `trim_to` の役目。
        let page = format!("{}直前の目印", "あ".repeat(300));
        let end = page.chars().count();
        let quirks = Quirks {
            unit: 11,
            ..ORDINARY
        };
        let text = read_field(&page, 0..end, Some(end), quirks).expect("手前の文章");
        assert!(text.ends_with("直前の目印"));
    }

    /// アプリごとに何が読めるかを実機で調べる診断。
    ///
    /// `GetFocusedElement` は前景に依存するため、前景を奪えない環境では
    /// 1 アプリ分しか見られない。ここでは `ElementFromHandle` で
    /// 開いている各ウィンドウを直接見て、**どのアプリでどの経路が使えるか**
    /// を一覧にする (テキストの中身は出さない。他人の画面の内容なので)。
    ///
    /// 実行: `cargo test -- --ignored --nocapture live_uia_probe_windows`
    #[test]
    #[ignore = "実際の UIA を叩く。開いているウィンドウに依存する"]
    fn live_uia_probe_windows() {
        use windows::Win32::Foundation::{HWND, LPARAM};
        use windows::Win32::UI::WindowsAndMessaging::{
            EnumWindows, GetWindowTextW, GetWindowThreadProcessId, IsWindowVisible,
        };

        // 可視のトップレベルウィンドウを集める。
        static mut WINDOWS: Vec<isize> = Vec::new();
        unsafe extern "system" fn collect(hwnd: HWND, _: LPARAM) -> windows::core::BOOL {
            // SAFETY: EnumWindows は単一スレッドから同期的に呼ぶ。
            unsafe {
                if IsWindowVisible(hwnd).as_bool() {
                    let ptr = &raw mut WINDOWS;
                    (*ptr).push(hwnd.0 as isize);
                }
            }
            true.into()
        }

        // SAFETY: コールバックは上で定義したもの。
        unsafe {
            let ptr = &raw mut WINDOWS;
            (*ptr).clear();
            let _ = EnumWindows(Some(collect), LPARAM(0));
        }
        // SAFETY: EnumWindows は同期的に完了している。
        let windows: Vec<isize> = unsafe {
            let ptr = &raw const WINDOWS;
            (*ptr).clone()
        };

        // SAFETY: このスレッドで COM を初期化し、最後に解放する。
        let com = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
        assert!(com.is_ok(), "COM を初期化できない");
        // SAFETY: COM は初期化済み。
        let automation: IUIAutomation =
            unsafe { CoCreateInstance(&CUIAutomation, None, CLSCTX_INPROC_SERVER) }
                .expect("UIA を生成できる");

        println!("{:<28} {:<16} 文字数", "ウィンドウ", "経路");
        println!("{}", "-".repeat(60));
        let mut probed = 0;
        for hwnd in windows {
            let mut buf = [0u16; 128];
            // SAFETY: hwnd は列挙で得た有効な値。
            let len = unsafe { GetWindowTextW(HWND(hwnd as *mut _), &mut buf) };
            if len <= 0 {
                continue; // タイトルの無いウィンドウは対象外。
            }
            let title: String = String::from_utf16_lossy(&buf[..len as usize])
                .chars()
                .take(26)
                .collect();
            let mut pid = 0u32;
            // SAFETY: hwnd は有効。
            unsafe { GetWindowThreadProcessId(HWND(hwnd as *mut _), Some(&mut pid)) };

            // SAFETY: automation と hwnd は有効。
            let element = match unsafe { automation.ElementFromHandle(HWND(hwnd as *mut _)) } {
                Ok(e) => e,
                Err(_) => {
                    println!("{title:<28} {:<16} -", "要素取得不可");
                    continue;
                }
            };
            // トップレベル要素の Name はウィンドウタイトルなので、それだけでは
            // 「テキストが読めるアプリか」が分からない。子コントロールまで
            // 降りて、実際に本文が読める経路があるかを見る。
            let mut best = read_element(&element);
            for child in child_windows(hwnd) {
                // SAFETY: child は列挙で得た有効な HWND。
                let Ok(child_element) =
                    (unsafe { automation.ElementFromHandle(HWND(child as *mut _)) })
                else {
                    continue;
                };
                let found = read_element(&child_element);
                if rank(found.source) > rank(best.source) {
                    best = found;
                }
                if best.source == ContextSource::TextPattern {
                    break; // これ以上良い経路は無い。
                }
            }

            println!(
                "{title:<28} {:<16} {}",
                best.source.label(),
                best.text.chars().count()
            );
            probed += 1;
        }

        // SAFETY: 上の CoInitializeEx と対。
        unsafe { CoUninitialize() };
        assert!(probed > 0, "調べられるウィンドウが 1 つも無かった");
    }

    /// 経路の望ましさ。大きいほど本文に近い。
    #[cfg(test)]
    fn rank(source: ContextSource) -> u8 {
        match source {
            ContextSource::TextPattern => 4,
            ContextSource::ValuePattern => 3,
            ContextSource::Legacy => 2,
            ContextSource::ElementName => 1,
            _ => 0,
        }
    }

    /// 子ウィンドウを列挙する (深さ 1 段、上限つき)。
    #[cfg(test)]
    fn child_windows(parent: isize) -> Vec<isize> {
        use windows::Win32::Foundation::{HWND, LPARAM};
        use windows::Win32::UI::WindowsAndMessaging::EnumChildWindows;

        static mut CHILDREN: Vec<isize> = Vec::new();
        unsafe extern "system" fn collect(hwnd: HWND, _: LPARAM) -> windows::core::BOOL {
            // SAFETY: EnumChildWindows は同期的に単一スレッドから呼ばれる。
            unsafe {
                let ptr = &raw mut CHILDREN;
                if (*ptr).len() < 40 {
                    (*ptr).push(hwnd.0 as isize);
                }
            }
            true.into()
        }

        // SAFETY: コールバックは上の定義。parent は有効な HWND。
        unsafe {
            let ptr = &raw mut CHILDREN;
            (*ptr).clear();
            let _ = EnumChildWindows(Some(HWND(parent as *mut _)), Some(collect), LPARAM(0));
            let ptr = &raw const CHILDREN;
            (*ptr).clone()
        }
    }

    /// 実機で UIA が動くことの確認。フォーカス次第で結果が変わるので
    /// 内容は問わず、**時間内に返ること**と panic しないことを見る。
    ///
    /// 実行: `cargo test -- --ignored --nocapture live_uia_capture`
    #[test]
    #[ignore = "実際の UIA を叩く。前景アプリに依存する"]
    fn live_uia_capture() {
        let started = std::time::Instant::now();
        let context = capture(true);
        let elapsed = started.elapsed();

        println!("経路   : {}", context.source.label());
        println!("文字数 : {}", context.text.chars().count());
        if let Some(text) = context.as_prompt_text() {
            let preview: String = text.chars().take(120).collect();
            println!("先頭   : {preview:?}");
        }
        println!("所要   : {elapsed:?}");

        assert!(
            elapsed < CAPTURE_TIMEOUT + Duration::from_millis(200),
            "打ち切りが効いていない: {elapsed:?}"
        );
        assert!(context.text.chars().count() <= MAX_CONTEXT_CHARS);
    }
}
