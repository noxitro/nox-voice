//! 録音開始と同時に、送り先への**接続だけ**を先に張っておく。
//!
//! # なぜ要るか (履歴 154 件の実測、2026-12-31)
//!
//! 接続プールは 90 秒使わないと接続を捨てる。話す間隔はたいていそれより
//! 長いので、録音のたびに TLS から張り直していた。整形 (Gemini) を、
//! 接続を張り直した回と使い回した回に分けると:
//!
//! | | 件数 | 接続できずに失敗 | 成功時の p50 |
//! |---|---|---|---|
//! | 張り直した (前回から 90 秒超) | 94 | **9 (9.6%)** | 1,268 ms |
//! | 使い回した | 60 | **0** | 728 ms |
//!
//! (差には発話の長さの違いも混ざる。接続の失敗が張り直した回だけに
//! 出ていることは、長さでは説明できない。)
//!
//! 話している間は通信していないので、その時間に接続を済ませておけば、
//! キーを離した後の待ち時間から接続の分が消える。1 回目の接続が失敗しても
//! 話している間に張り直せるので、失敗そのものも減る。
//!
//! # 何も送らない
//!
//! 送るのは `HEAD /` だけで、音声・文字・API キーのどれも載せない。
//! 宛先は**その録音で実際に使う相手だけ** ([`origins`])。使わない相手へ
//! 「使うかもしれない」で接続すると、README の「何がどこへ行くか」の表が
//! 嘘になる。
//!
//! # 録音を待たせない
//!
//! 切り離したスレッドで走り、結果は誰も待たない。失敗してもログに残すだけで、
//! 本番の要求は今までどおり自分で接続する。

use std::time::{Duration, Instant};

use crate::config::{Config, FormatStrategy};
use crate::local_stt::EnginePlan;

/// 1 回の接続の見切り。
const TIMEOUT: Duration = Duration::from_secs(5);

/// 失敗したときに試し直す回数と間隔。
///
/// 録音は中央値で 15 秒あるので、話している間に 2 回は試し直せる。
const RETRIES: u32 = 2;
const RETRY_PAUSE: Duration = Duration::from_millis(500);

/// この録音で使う送り先 (scheme + host + port) を、重複なしで並べる。
///
/// - 音声認識: 「ローカルのみ」なら Groq へは繋がない
/// - 整形: 有効なときだけ。同時方式なら控えも毎回呼ぶので含める。直列では
///   控えは主が落ちたときしか呼ばないので含めない
/// - 画面質問: 整形はしないが、回答に Gemini を使う
/// - キーが無い相手は、どのみち呼ばないので含めない
pub fn origins(cfg: &Config, screen_ask: bool) -> Vec<String> {
    let mut urls: Vec<String> = Vec::new();
    let has_groq_key = cfg.groq_key().secret.is_some();

    if EnginePlan::from_mode(cfg.local_stt_mode).use_cloud && has_groq_key {
        urls.push(cfg.groq_endpoint.clone());
    }
    let formats = cfg.formatting_enabled && !screen_ask;
    if (formats || screen_ask) && cfg.gemini_key().secret.is_some() {
        urls.push(cfg.gemini_url());
    }
    if formats && cfg.format_strategy == FormatStrategy::Parallel {
        if cfg.format_fallback_enabled && has_groq_key {
            urls.push(cfg.groq_chat_endpoint.clone());
        }
        if cfg.openrouter_key().secret.is_some() {
            urls.push(cfg.openrouter_chat_endpoint.clone());
        }
    }

    let mut origins: Vec<String> = Vec::new();
    for url in urls {
        // 読めない URL は本番の要求が理由つきで失敗する。ここでは黙って飛ばす。
        let Ok(parsed) = reqwest::Url::parse(&url) else {
            continue;
        };
        let origin = parsed.origin().ascii_serialization();
        if !origins.contains(&origin) {
            origins.push(origin);
        }
    }
    origins
}

/// 送り先への接続を裏で張り始める。**呼び出し側は待たない。**
///
/// キーの解決 (`.env` の読み取り) も裏のスレッドで行う。録音開始の経路に
/// ファイルの読み取りを足さないため。
pub fn start(client: reqwest::blocking::Client, cfg: Config, screen_ask: bool) {
    let spawned = std::thread::Builder::new()
        .name("nox-warmup".to_string())
        .spawn(move || {
            for origin in origins(&cfg, screen_ask) {
                let client = client.clone();
                // 送り先ごとに分ける。1 社が遅くても他を待たせない。
                let spawned = std::thread::Builder::new()
                    .name("nox-warmup-one".to_string())
                    .spawn(move || {
                        connect(&client, &origin);
                    });
                if let Err(e) = spawned {
                    log::warn!("接続の先回りを始められません: {e}");
                }
            }
        });
    if let Err(e) = spawned {
        log::warn!("接続の先回りを始められません: {e}");
    }
}

/// 1 つの送り先へ接続する。応答の中身と状態コードは問わない
/// (404 でも、接続はプールに残る)。繋がったら真。
fn connect(client: &reqwest::blocking::Client, origin: &str) -> bool {
    let started = Instant::now();
    for attempt in 0..=RETRIES {
        if attempt > 0 {
            std::thread::sleep(RETRY_PAUSE);
        }
        match client.head(format!("{origin}/")).timeout(TIMEOUT).send() {
            Ok(_) => {
                log::info!(
                    "接続を先に張りました: {origin} / {} ms / 試行 {} 回",
                    started.elapsed().as_millis(),
                    attempt + 1
                );
                return true;
            }
            Err(e) => log::warn!(
                "接続の先回りに失敗しました ({origin}, 試行 {} 回目): {}",
                attempt + 1,
                crate::stt::error_chain(&e)
            ),
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{LocalSttMode, Secret};
    use crate::http_test_server::{CannedResponse, TestServer};
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    const GROQ: &str = "https://api.groq.com";
    const GEMINI: &str = "https://generativelanguage.googleapis.com";
    const OPENROUTER: &str = "https://openrouter.ai";

    /// 3 社ともキーがある設定。環境変数や `.env` に左右されないよう、
    /// キーが**ある**場合だけを確かめる (無い場合は開発機の環境で変わる)。
    fn cfg() -> Config {
        Config {
            groq_api_key: Secret::new("gsk_x"),
            gemini_api_key: Secret::new("g_x"),
            openrouter_api_key: Secret::new("sk-or-x"),
            ..Config::default()
        }
    }

    #[test]
    fn the_parallel_strategy_warms_every_provider_once() {
        // Groq は音声認識と整形の両方で使うが、接続先は 1 つ。
        assert_eq!(origins(&cfg(), false), vec![GROQ, GEMINI, OPENROUTER]);
    }

    #[test]
    fn the_sequential_strategy_does_not_touch_the_fallbacks() {
        // 直列では、控えは主が落ちたときしか呼ばない。
        let cfg = Config {
            format_strategy: FormatStrategy::Sequential,
            ..cfg()
        };
        assert_eq!(origins(&cfg, false), vec![GROQ, GEMINI]);
    }

    /// 「ローカルのみ」で整形もオフなら、録音では外部へ何も送らない
    /// (README の約束)。接続だけでも破ってはいけない。
    #[test]
    fn local_only_without_formatting_contacts_nobody() {
        let cfg = Config {
            local_stt_mode: LocalSttMode::Only,
            formatting_enabled: false,
            ..cfg()
        };
        assert!(origins(&cfg, false).is_empty());
    }

    #[test]
    fn local_only_with_formatting_contacts_only_the_formatters() {
        let cfg = Config {
            local_stt_mode: LocalSttMode::Only,
            format_fallback_enabled: false,
            ..cfg()
        };
        // Groq は音声認識にも整形にも使わないので、繋がない。
        assert_eq!(origins(&cfg, false), vec![GEMINI, OPENROUTER]);
    }

    #[test]
    fn formatting_off_warms_only_the_transcriber() {
        let cfg = Config {
            formatting_enabled: false,
            ..cfg()
        };
        assert_eq!(origins(&cfg, false), vec![GROQ]);
    }

    /// 画面質問は整形をしない (控えも使わない) が、回答は Gemini が返す。
    #[test]
    fn a_screen_question_warms_the_transcriber_and_gemini_only() {
        let cfg = Config {
            formatting_enabled: false,
            ..cfg()
        };
        assert_eq!(origins(&cfg, true), vec![GROQ, GEMINI]);
        assert_eq!(origins(&self::cfg(), true), vec![GROQ, GEMINI]);
    }

    #[test]
    fn an_unreadable_endpoint_is_skipped() {
        let cfg = Config {
            groq_endpoint: "これは URL ではない".to_string(),
            formatting_enabled: false,
            ..cfg()
        };
        assert!(origins(&cfg, false).is_empty());
    }

    /// 本文も認証ヘッダも載せない。状態コードが 404 でも「繋がった」。
    #[test]
    fn the_request_carries_nothing_and_any_status_counts() {
        let server = TestServer::start(vec![CannedResponse::status(404, "")]);
        let client = crate::stt::build_http_client().expect("クライアント");
        let origin = reqwest::Url::parse(&server.url())
            .expect("URL")
            .origin()
            .ascii_serialization();
        assert!(connect(&client, &origin));

        let requests = server.requests();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].path, "/");
        assert!(requests[0].body.is_empty(), "本文を送っている");
        for header in ["authorization", "x-goog-api-key", "cookie"] {
            assert!(
                requests[0].header(header).is_none(),
                "{header} を送っている"
            );
        }
    }

    /// 受け付けた接続を `drops` 回だけ黙って切り、その後は 404 を返す。
    /// 返すのは宛先と、受け付けた回数。
    fn flaky_server(drops: usize) -> (String, Arc<AtomicUsize>) {
        let listener = TcpListener::bind("127.0.0.1:0").expect("ポートを確保できる");
        let origin = format!("http://{}", listener.local_addr().expect("アドレス"));
        let accepted = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&accepted);
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { break };
                if counter.fetch_add(1, Ordering::SeqCst) < drops {
                    continue;
                }
                let _ = stream.read(&mut [0u8; 1024]);
                let _ = stream.write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 0\r\n\r\n");
            }
        });
        (origin, accepted)
    }

    /// 1 回目の接続が落ちても、話している間に張り直す。
    #[test]
    fn a_failed_first_connection_is_tried_again() {
        let client = crate::stt::build_http_client().expect("クライアント");
        let (origin, accepted) = flaky_server(1);
        assert!(connect(&client, &origin));
        assert_eq!(accepted.load(Ordering::SeqCst), 2);
    }

    /// 繋がらない相手には、決めた回数だけ試して静かに諦める。
    #[test]
    fn a_dead_host_is_given_up_quietly() {
        let client = crate::stt::build_http_client().expect("クライアント");
        let (origin, accepted) = flaky_server(usize::MAX);
        assert!(!connect(&client, &origin));
        assert_eq!(accepted.load(Ordering::SeqCst), RETRIES as usize + 1);
    }

    /// 先に張った接続が、話し終わる頃にも使えるかを測る。**キーは要らない。**
    ///
    /// 2026-12-31 の実測: 空き 10〜75 秒の 140 本で、死んでいた接続は 0。
    ///
    /// ```text
    /// cargo test --lib live_idle_connections -- --ignored --nocapture
    /// ```
    #[test]
    #[ignore = "ネットワークを使う (API キーは不要、約 80 秒)"]
    fn live_idle_connections_survive() {
        const EACH: u64 = 14;
        // 最後は、プールが接続を捨てる 90 秒の手前。
        const IDLE_SECS: [u64; 3] = [15, 45, 75];

        let probe = |origin: &str, idle: u64| -> Result<u128, String> {
            let client = crate::stt::build_http_client()?;
            let head = || client.head(format!("{origin}/")).timeout(TIMEOUT).send();
            crate::stt::send_reconnecting(head).map_err(|e| crate::stt::error_chain(&e))?;
            std::thread::sleep(Duration::from_secs(idle));
            let started = Instant::now();
            head().map_err(|e| format!("{idle} 秒後: {}", crate::stt::error_chain(&e)))?;
            Ok(started.elapsed().as_millis())
        };

        let mut dead = Vec::new();
        std::thread::scope(|scope| {
            let mut groups = Vec::new();
            for origin in [GEMINI, GROQ] {
                for idle in IDLE_SECS {
                    let handles: Vec<_> = (0..EACH)
                        .map(|n| {
                            scope.spawn(move || {
                                // 一斉には繋がない。
                                std::thread::sleep(Duration::from_millis(200 * n));
                                probe(origin, idle)
                            })
                        })
                        .collect();
                    groups.push((origin, idle, handles));
                }
            }
            for (origin, idle, handles) in groups {
                let mut alive = Vec::new();
                for handle in handles {
                    match handle.join().expect("計測") {
                        Ok(ms) => alive.push(ms),
                        Err(e) => dead.push(e),
                    }
                }
                alive.sort_unstable();
                println!(
                    "{origin} {idle} 秒後: 生きていた {} / {EACH} 本 (中央値 {:?} ms)",
                    alive.len(),
                    alive.get(alive.len() / 2)
                );
            }
        });
        assert!(dead.is_empty(), "遊ばせた接続が使えない: {dead:?}");
    }

    /// 接続を張り直す費用と、落ちる割合を、本体と同じクライアントで測る。
    /// **キーは要らない。** 送るのは `HEAD /` だけ。
    ///
    /// ```text
    /// cargo test --lib live_handshake_cost -- --ignored --nocapture
    /// ```
    #[test]
    #[ignore = "ネットワークを使う (API キーは不要)"]
    fn live_handshake_cost() {
        const ROUNDS: usize = 50;
        let measure = |origin: &'static str| {
            let url = format!("{origin}/");
            let (mut cold, mut warm) = (Vec::new(), Vec::new());
            let (mut rescued, mut failed) = (0, 0);
            for _ in 0..ROUNDS {
                // クライアントを作り直す = 接続が 1 本も無い状態。
                let client = crate::stt::build_http_client().expect("クライアント");
                let mut sends = 0;
                let started = Instant::now();
                let first = crate::stt::send_reconnecting(|| {
                    sends += 1;
                    client.head(&url).timeout(TIMEOUT).send()
                });
                if let Err(e) = first {
                    failed += 1;
                    println!("{origin}: 失敗: {}", crate::stt::error_chain(&e));
                    continue;
                }
                cold.push(started.elapsed().as_millis());
                rescued += usize::from(sends > 1);
                let started = Instant::now();
                if client.head(&url).timeout(TIMEOUT).send().is_ok() {
                    warm.push(started.elapsed().as_millis());
                }
            }
            let median = |values: &mut Vec<u128>| {
                values.sort_unstable();
                values.get(values.len() / 2).copied()
            };
            println!(
                "{origin}: 張り直し {:?} ms → 使い回し {:?} ms (中央値) / {ROUNDS} 回中 \
                 繋ぎ直しで通った {rescued} 回・最後まで失敗 {failed} 回",
                median(&mut cold),
                median(&mut warm)
            );
            failed
        };
        let failures: usize = std::thread::scope(|scope| {
            [GROQ, GEMINI]
                .map(|origin| scope.spawn(move || measure(origin)))
                .into_iter()
                .map(|handle| handle.join().expect("計測"))
                .sum()
        });
        assert_eq!(failures, 0, "繋ぎ直しても通らない接続がある");
    }
}
