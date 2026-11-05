//! 翻译：对接任意 OpenAI 兼容接口（Ollama / LM Studio / llama.cpp server / 云端 API）。
//!
//! 刻意不在 Fukidashi 里加载模型：模型的运行、量化、更新都交给这些成熟的服务，
//! Fukidashi 只管挑模型、带上下文发请求。

use crate::games::Term;
use crate::model::Event;
use serde::Deserialize;
use serde_json::{json, Value};
use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tauri::{AppHandle, Emitter};
use tokio::sync::mpsc::{unbounded_channel, UnboundedReceiver, UnboundedSender};

/// 快进刷屏时只翻最新这么多句，避免队列越积越长、译文越来越滞后。
const MAX_PENDING: usize = 3;
/// 本地模型首次加载可能要十几秒，留足余量。
const TIMEOUT: Duration = Duration::from_secs(60);

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TranslatorConfig {
    pub enabled: bool,
    /// 形如 http://127.0.0.1:11434/v1
    pub base_url: String,
    pub model: String,
    #[serde(default)]
    pub api_key: String,
    /// 目标语言，直接写进提示词，如「简体中文」
    pub target: String,
    /// 带上前几句的原文与译文作上下文，保持人名、语气一致
    pub context: usize,
    /// 边翻译边整理剧情笔记和用语集的通用模型；空着就不整理
    #[serde(default)]
    pub summary_model: String,
}

impl TranslatorConfig {
    /// 开着且选了模型
    fn ready(&self) -> bool {
        self.enabled && !self.model.is_empty()
    }
}

/// 当前游戏的翻译资料
#[derive(Debug, Clone, Default)]
pub struct GameNotes {
    /// 游戏 exe 路径；演示模式为 None，不整理
    pub game: Option<String>,
    pub glossary: Vec<Term>,
    /// 剧情笔记：人物、关系、剧情概要
    pub notes: String,
}

/// 后台整理完一次：（游戏, 新笔记, 新词条）落盘，返回合并后的整张用语集
type OnSummary = Arc<dyn Fn(&str, &str, Vec<Term>) -> Vec<Term> + Send + Sync>;

pub struct Translator {
    config: Arc<Mutex<Option<TranslatorConfig>>>,
    notes: Arc<Mutex<GameNotes>>,
    queue: UnboundedSender<Job>,
}

/// 内存里留的上下文上限，也是重连时最多从历史里取回的句数
pub const HISTORY: usize = 32;
/// 每翻这么多句整理一次笔记
const SUMMARY_EVERY: usize = 30;
/// 整理用的是通用模型，可能还要先思考，比翻译慢得多
const SUMMARY_TIMEOUT: Duration = Duration::from_secs(300);

enum Job {
    Line { id: u64, text: String },
    /// 换了游戏或重新附加：旧的上下文作废，换成这个游戏之前的（原文, 译文）
    Reset { seed: Vec<(String, String)> },
}

impl Translator {
    /// `on_done` 在每句译完时调用（id, 译文, 模型名），用来落库；
    /// `on_summary` 在后台整理完笔记时调用，见 [`OnSummary`]
    pub fn new(
        app: AppHandle,
        on_done: impl Fn(u64, &str, &str) + Send + 'static,
        on_summary: impl Fn(&str, &str, Vec<Term>) -> Vec<Term> + Send + Sync + 'static,
    ) -> Self {
        let (tx, rx) = unbounded_channel();
        let config = Arc::new(Mutex::new(None));
        let notes = Arc::new(Mutex::new(GameNotes::default()));
        let state = Shared { config: config.clone(), notes: notes.clone(), on_summary: Arc::new(on_summary) };
        tauri::async_runtime::spawn(worker(app, state, rx, on_done));
        Self { config, notes, queue: tx }
    }

    pub fn configure(&self, cfg: TranslatorConfig) {
        *self.config.lock().unwrap() = Some(cfg);
    }

    /// 当前选的模型；还没配置时为空
    pub fn model(&self) -> String {
        self.config.lock().unwrap().as_ref().map(|c| c.model.clone()).unwrap_or_default()
    }

    /// 用户改了用语集；不是当前游戏的就不管
    pub fn set_glossary(&self, game: &str, terms: Vec<Term>) {
        let mut n = self.notes.lock().unwrap();
        if n.game.as_deref().is_some_and(|g| same_game(g, game)) {
            n.glossary = terms;
        }
    }

    /// 用户改了剧情笔记；不是当前游戏的就不管
    pub fn set_notes(&self, game: &str, notes: String) {
        let mut n = self.notes.lock().unwrap();
        if n.game.as_deref().is_some_and(|g| same_game(g, game)) {
            n.notes = notes;
        }
    }

    /// 交给翻译；翻译没开时返回 false
    pub fn submit(&self, id: u64, text: &str) -> bool {
        let ready = self.config.lock().unwrap().as_ref().is_some_and(TranslatorConfig::ready);
        if ready {
            let _ = self.queue.send(Job::Line { id, text: text.to_string() });
        }
        ready
    }

    /// 换游戏：带上这个游戏之前翻过的（原文, 译文）和它的用语集、剧情笔记
    pub fn reset(&self, seed: Vec<(String, String)>, notes: GameNotes) {
        *self.notes.lock().unwrap() = notes;
        let _ = self.queue.send(Job::Reset { seed });
    }
}

fn same_game(a: &str, b: &str) -> bool {
    crate::games::key(a) == crate::games::key(b)
}

/// 翻译线程和后台整理共用的状态
#[derive(Clone)]
struct Shared {
    config: Arc<Mutex<Option<TranslatorConfig>>>,
    notes: Arc<Mutex<GameNotes>>,
    on_summary: OnSummary,
}

async fn worker(app: AppHandle, state: Shared, mut rx: UnboundedReceiver<Job>, on_done: impl Fn(u64, &str, &str)) {
    let client = reqwest::Client::builder().timeout(TIMEOUT).build().expect("HTTP 客户端");
    let mut history: VecDeque<(String, String)> = VecDeque::new();
    let mut pending: VecDeque<(u64, String)> = VecDeque::new();
    // 上次整理以来译了几句；同一时间只跑一次整理
    let mut since_summary = 0;
    let summarizing = Arc::new(AtomicBool::new(false));

    loop {
        // 一次把积压的都取出来，再决定翻哪些
        if pending.is_empty() {
            match rx.recv().await {
                Some(job) => apply(job, &mut pending, &mut history, &mut since_summary),
                None => return,
            }
        }
        while let Ok(job) = rx.try_recv() {
            apply(job, &mut pending, &mut history, &mut since_summary);
        }
        while pending.len() > MAX_PENDING {
            let (id, _) = pending.pop_front().unwrap();
            emit(&app, id, None, Some("跳过：句子来得太快".into()), true);
        }
        let Some((id, text)) = pending.pop_front() else { continue };

        let Some(cfg) = state.config.lock().unwrap().clone().filter(TranslatorConfig::ready) else { continue };
        let skip = history.len().saturating_sub(cfg.context);
        let ctx: Vec<_> = history.iter().skip(skip).cloned().collect();
        let (terms, notes) = {
            let n = state.notes.lock().unwrap();
            // 只带这句里出现的词条：整张表都塞进去会稀释注意力，也让提示词越来越长
            let terms: Vec<Term> = n.glossary.iter().filter(|t| text.contains(&t.source)).cloned().collect();
            (terms, n.notes.clone())
        };

        let partial = |so_far: &str| emit(&app, id, Some(so_far.to_string()), None, false);
        match translate(&client, &cfg, &ctx, &terms, &notes, &text, partial).await {
            Ok(out) => {
                history.push_back((text, out.clone()));
                while history.len() > HISTORY {
                    history.pop_front();
                }
                on_done(id, &out, &cfg.model);
                emit(&app, id, Some(out), None, true);

                since_summary += 1;
                if since_summary >= SUMMARY_EVERY
                    && !cfg.summary_model.is_empty()
                    && !summarizing.swap(true, Ordering::SeqCst)
                {
                    since_summary = 0;
                    let recent: Vec<_> = history.iter().skip(history.len().saturating_sub(SUMMARY_EVERY)).cloned().collect();
                    let (app, state, cfg, busy) = (app.clone(), state.clone(), cfg.clone(), summarizing.clone());
                    tauri::async_runtime::spawn(async move {
                        update_notes(&app, &state, &cfg, &recent).await;
                        busy.store(false, Ordering::SeqCst);
                    });
                }
            }
            Err(e) => emit(&app, id, None, Some(e), true),
        }
    }
}

fn apply(
    job: Job,
    pending: &mut VecDeque<(u64, String)>,
    history: &mut VecDeque<(String, String)>,
    since_summary: &mut usize,
) {
    match job {
        Job::Line { id, text } => pending.push_back((id, text)),
        Job::Reset { seed } => {
            pending.clear();
            *history = seed.into();
            *since_summary = 0;
        }
    }
}

/// 后台整理一次：用摘要模型把最近的台词并进剧情笔记，顺带挑出新的人名、专有名词补进用语集
async fn update_notes(app: &AppHandle, state: &Shared, cfg: &TranslatorConfig, recent: &[(String, String)]) {
    let before = state.notes.lock().unwrap().clone();
    let Some(game) = before.game.clone() else { return };
    let t = std::time::Instant::now();
    let result = summarize(cfg, &before, recent).await;
    let (notes, terms) = match result {
        Ok(r) => r,
        Err(e) => {
            println!("[rust] 整理剧情笔记失败: {e}");
            return;
        }
    };
    {
        // 整理期间换了游戏，或用户自己改过笔记：这次的结果作废，用户写的优先
        let mut cur = state.notes.lock().unwrap();
        if cur.game != before.game || cur.notes != before.notes {
            return;
        }
        cur.notes = notes.clone();
    }
    println!("[rust] 剧情笔记已更新（{} 字，新词条 {} 条，{:?}）", notes.chars().count(), terms.len(), t.elapsed());
    let merged = (state.on_summary)(&game, &notes, terms);
    {
        let mut cur = state.notes.lock().unwrap();
        if cur.game == before.game {
            cur.glossary = merged;
        }
    }
    let _ = app.emit(crate::EVENT, Event::Notes { game });
}

/// 整理用的提示词：旧笔记、已有词条、最近的台词 → JSON 格式的新笔记和新词条
fn summary_messages(cfg: &TranslatorConfig, prev: &GameNotes, recent: &[(String, String)]) -> Vec<Value> {
    let target = &cfg.target;
    let system = format!(
        "你在协助翻译一部日本视觉小说（galgame）。根据已有的剧情笔记和最近的台词，更新剧情笔记，并整理需要统一译法的用语。\n\
         只输出一个 JSON 对象，格式为：{{\"notes\": \"…\", \"terms\": [{{\"source\": \"日文原词\", \"target\": \"译法\", \"note\": \"说明\"}}]}}\n\
         notes：用{target}写，不超过 400 字，分三部分：登场人物（性别、身份、彼此关系、互相怎么称呼）、到目前为止的剧情概要、当前场景（谁在场、谁在对谁说话）。\
         保留旧笔记里仍然成立的内容，与新台词矛盾时以新台词为准。没有把握的事不要写。\n\
         terms：只列最近台词里出现、且不在已有用语中的人名、地名、组织名、作品名等专有名词，以及「〜くん」「〜さん」这类固定称呼，\
         target 是译成{target}的统一译法，note 写性别或身份（如「女，主角的同学」）。普通词语不要列，最多 10 条，没有就给空数组。"
    );
    let existing = if prev.glossary.is_empty() { "（无）".to_string() } else { glossary_lines(&prev.glossary) };
    let lines: Vec<String> = recent.iter().map(|(src, dst)| format!("{src}\n→ {dst}")).collect();
    let user = format!(
        "已有剧情笔记：\n{}\n\n已有用语：\n{existing}\n\n最近的台词（日文原文 → 译文）：\n{}",
        if prev.notes.trim().is_empty() { "（无）" } else { prev.notes.trim() },
        lines.join("\n")
    );
    vec![json!({ "role": "system", "content": system }), json!({ "role": "user", "content": user })]
}

async fn summarize(
    cfg: &TranslatorConfig,
    prev: &GameNotes,
    recent: &[(String, String)],
) -> Result<(String, Vec<Term>), String> {
    let client = reqwest::Client::builder().timeout(SUMMARY_TIMEOUT).build().map_err(|e| e.to_string())?;
    let body = json!({
        "model": cfg.summary_model,
        "messages": summary_messages(cfg, prev, recent),
        "temperature": 0.3,
        "response_format": { "type": "json_object" },
        "stream": false,
    });
    let resp = post(&client, cfg, endpoint(&cfg.base_url, "chat/completions"), &body).await?;
    let v: Value = resp.json().await.map_err(|e| format!("响应不是 JSON：{e}"))?;
    let content = v.pointer("/choices/0/message/content").and_then(Value::as_str).ok_or("响应里没有内容")?;
    parse_summary(content, recent)
}

/// 解析摘要模型的输出。词条只收原文里真出现过的，免得模型凭空编出人名
fn parse_summary(content: &str, recent: &[(String, String)]) -> Result<(String, Vec<Term>), String> {
    #[derive(Deserialize)]
    struct Out {
        notes: String,
        #[serde(default)]
        terms: Vec<Term>,
    }
    let s = strip_think(content);
    let json = match (s.find('{'), s.rfind('}')) {
        (Some(a), Some(b)) if a < b => &s[a..=b],
        _ => return Err("输出里没有 JSON".into()),
    };
    let out: Out = serde_json::from_str(json).map_err(|e| format!("输出不是约定的格式：{e}"))?;
    let notes = out.notes.trim().to_string();
    if notes.is_empty() {
        return Err("笔记是空的".into());
    }
    let mut terms: Vec<Term> = vec![];
    for t in out.terms {
        let t = Term { source: t.source.trim().into(), target: t.target.trim().into(), note: t.note.trim().into() };
        let seen = recent.iter().any(|(src, _)| src.contains(&t.source));
        let fine = looks_like_name(&t.source) && !t.target.is_empty() && !t.source.contains("->") && !t.target.contains("->");
        if seen && fine && !terms.iter().any(|x| x.source == t.source) {
            terms.push(t);
        }
    }
    terms.truncate(10);
    Ok((notes, terms))
}

/// 自动词条只收名字一类。小模型常把「いいっ」「しちゃったね」这种普通说法也列进来，
/// 一旦进了用语集就会被硬套（实测把「だから……いいっ」译成了「所以……好棒」）。
/// 去掉称呼后缀，剩下的部分不能再有平假名。
fn looks_like_name(s: &str) -> bool {
    const SUFFIX: [&str; 9] = ["さん", "くん", "ちゃん", "さま", "様", "君", "先輩", "せんぱい", "先生"];
    let base = SUFFIX.iter().find_map(|x| s.strip_suffix(x)).unwrap_or(s);
    !base.is_empty() && !base.chars().any(|c| ('\u{3041}'..='\u{3096}').contains(&c))
}

fn emit(app: &AppHandle, id: u64, text: Option<String>, error: Option<String>, done: bool) {
    let _ = app.emit(crate::EVENT, Event::Translation { id, text, error, done });
}

/// 专门训练过的翻译模型各有固定的提示词格式，不按它来质量会明显下降。
/// 按模型名识别；其余模型用通用的指令式提示词。
#[derive(Debug, PartialEq)]
enum Template {
    /// Sakura-GalTransl / GalTransl，以及沿用同一格式的 Sakura v1.5（Qwen3）：
    /// 历史译文拼进同一条用户消息
    GalTransl { v15: bool },
    /// Sakura 系列：多轮对话，用户消息带固定前缀
    Sakura,
    /// PLaMo 3 Translate：PFML3 格式的纯文本提示词，不走 chat 接口（见 `pfml`）
    Plamo { lang: &'static str },
    Generic,
}

impl Template {
    fn of(model: &str) -> Self {
        let m = model.to_lowercase();
        if m.contains("galtransl") {
            Self::GalTransl { v15: false }
        } else if m.contains("sakura") && (m.contains("qwen3") || m.contains("v1.5")) {
            Self::GalTransl { v15: true }
        } else if m.contains("sakura") {
            Self::Sakura
        } else if m.contains("plamo") && m.contains("translate") {
            Self::Plamo { lang: "zh-hans" }
        } else {
            Self::Generic
        }
    }

    /// Sakura / GalTransl 只训练过日译简中，提示词也写死了简体中文；
    /// 目标语言是别的时候改用通用提示词，不然配置里的目标语言会被悄悄忽略。
    /// PLaMo 要的是语言代码，按目标语言换算。
    fn for_config(cfg: &TranslatorConfig) -> Self {
        match Self::of(&cfg.model) {
            Self::GalTransl { .. } | Self::Sakura if cfg.target != "简体中文" => Self::Generic,
            Self::Plamo { .. } => match plamo_lang(&cfg.target) {
                Some(lang) => Self::Plamo { lang },
                None => Self::Generic,
            },
            t => t,
        }
    }

    /// (temperature, top_p)，取各模型作者的推荐值
    fn sampling(&self) -> (f32, f32) {
        match self {
            Self::GalTransl { .. } => (0.3, 0.8),
            Self::Sakura => (0.1, 0.3),
            Self::Plamo { .. } => (0.0, 1.0),
            Self::Generic => (0.2, 0.9),
        }
    }
}

fn plamo_lang(target: &str) -> Option<&'static str> {
    match target {
        "简体中文" => Some("zh-hans"),
        "繁體中文" => Some("zh-hant"),
        "English" => Some("en"),
        _ => None,
    }
}

/// PLaMo 输出到这些标记就结束了
const PLAMO_STOP: [&str; 2] = ["<|plamo:tag|>", "<|plamo:bos|>"];

/// PLaMo 3 Translate 的 PFML3 提示词，与官方 chat_template.jinja 的输出一致（BOS 由服务端加）：
/// 前文以「原文、译文」对依次排在前面，最后是待翻译的原文和空的译文段。
fn pfml(ctx: &[(String, String)], terms: &[Term], notes: &str, text: &str, lang: &str) -> String {
    const TAG: &str = "<|plamo:tag|>";
    // 游戏文本里不会真有这种标记，以防万一去掉，免得打乱格式
    let input = |s: &str| format!("{TAG}input<|plamo:key|>lang<|plamo:val|>ja<|plamo:msg|>{}", s.replace("<|plamo:", ""));
    let output = format!("{TAG}output<|plamo:key|>lang<|plamo:val|>{lang}<|plamo:msg|>");
    let mut p = format!("{TAG}dataset<|plamo:msg|>translation");
    // 剧情笔记放进 context 段：官方模板里给参考资料的位置，紧跟在开头
    if !notes.trim().is_empty() {
        p += &format!("{TAG}context<|plamo:msg|>{}", notes.trim().replace("<|plamo:", ""));
    }
    for (src, dst) in ctx {
        p += &input(src);
        p += &output;
        p += &dst.replace("<|plamo:", "");
    }
    // 用语集排在前文之后、待译句之前；PLaMo 没有备注栏
    if !terms.is_empty() {
        p += &format!("{TAG}glossary");
        for t in terms {
            p += &format!("<|plamo:index|>{}<|plamo:item|>{}", t.source.replace("<|plamo:", ""), t.target.replace("<|plamo:", ""));
        }
    }
    p += &input(text);
    p += &output;
    p
}

/// 一行一条 `原词->译词 #备注`，Sakura 系列模型卡里的术语表写法
fn glossary_lines(terms: &[Term]) -> String {
    terms.iter().map(Term::line).collect::<Vec<_>>().join("\n")
}

/// `notes` 只给通用模型：Sakura 系列的提示词是训练时定死的，塞进别的内容反而会拖累质量
fn messages(cfg: &TranslatorConfig, ctx: &[(String, String)], terms: &[Term], notes: &str, text: &str) -> Vec<Value> {
    let system = |s: &str| json!({ "role": "system", "content": s });
    let user = |s: String| json!({ "role": "user", "content": s });

    match Template::for_config(cfg) {
        Template::GalTransl { v15 } => {
            // 与 LunaTranslator 一致：术语表为空时整段省略。按模型卡留一个空术语表段落，
            // 模型会把历史和指令当成原文一起复述出来。
            // 有术语表时按模型卡的完整模板：历史翻译、术语表、指令、原文
            let mut prompt = String::new();
            if !ctx.is_empty() {
                let history: Vec<&str> = ctx.iter().map(|(_, dst)| dst.as_str()).collect();
                prompt += &format!("历史翻译：{}\n\n", history.join("\n"));
            }
            if !terms.is_empty() {
                prompt += &format!(
                    "参考以下术语表（可为空，格式为src->dst #备注）：\n{}\n根据以上术语表的对应关系和备注，",
                    glossary_lines(terms)
                );
            }
            if !ctx.is_empty() {
                prompt += "结合历史剧情和上下文，";
            }
            prompt += "将下面的文本从日文翻译成简体中文：\n";
            prompt += text;
            let sys = if v15 {
                "你是一个日本二次元领域的日语翻译模型，可以流畅通顺地以日本轻小说/漫画/Galgame的风格将日文翻译成简体中文，                 并联系上下文正确使用人称代词，不擅自添加原文中没有的代词。"
            } else {
                "你是一个视觉小说翻译模型，可以通顺地使用给定的术语表以指定的风格将日文翻译成简体中文，                 并联系上下文正确使用人称代词，注意不要混淆使役态和被动态的主语和宾语，                 不要擅自添加原文中没有的特殊符号，也不要擅自增加或减少换行。"
            };
            vec![system(sys), user(prompt)]
        }
        Template::Sakura => {
            let ask = |t: &str| format!("将下面的日文文本翻译成中文：{t}");
            let mut msgs = vec![system(
                "你是一个轻小说翻译模型，可以流畅通顺地以日本轻小说的风格将日文翻译成简体中文，                 并联系上下文正确使用人称代词，不擅自添加原文中没有的代词。",
            )];
            for (src, dst) in ctx {
                msgs.push(user(ask(src)));
                msgs.push(json!({ "role": "assistant", "content": dst }));
            }
            // 有术语表时换成模型卡里带术语表的那种问法
            msgs.push(user(if terms.is_empty() {
                ask(text)
            } else {
                format!(
                    "根据以下术语表（可以为空）：\n{}\n将下面的日文文本根据对应关系和备注翻译成中文：{text}",
                    glossary_lines(terms)
                )
            }));
            msgs
        }
        // PLaMo 不走 chat 接口，用不到这里
        Template::Generic | Template::Plamo { .. } => {
            let mut sys = format!(
                "你是视觉小说的翻译。把用户给出的日文台词翻译成{}。                 保持人名、称呼与前文一致，保留说话人的语气，「」等引号原样保留。                 只输出译文本身，不要解释、不要注音、不要加引号以外的任何内容。",
                cfg.target
            );
            if !notes.trim().is_empty() {
                sys += &format!("\n剧情笔记（供参考，判断说话人、人称与语气）：\n{}", notes.trim());
            }
            if !terms.is_empty() {
                sys += &format!("\n以下用语必须按指定译法翻译（原文->译文 #备注）：\n{}", glossary_lines(terms));
            }
            let mut msgs = vec![system(&sys)];
            for (src, dst) in ctx {
                msgs.push(user(src.clone()));
                msgs.push(json!({ "role": "assistant", "content": dst }));
            }
            msgs.push(user(text.to_string()));
            msgs
        }
    }
}

fn endpoint(base: &str, path: &str) -> String {
    format!("{}/{path}", base.trim().trim_end_matches('/'))
}

fn authed(req: reqwest::RequestBuilder, key: &str) -> reqwest::RequestBuilder {
    if key.trim().is_empty() { req } else { req.bearer_auth(key.trim()) }
}

async fn translate(
    client: &reqwest::Client,
    cfg: &TranslatorConfig,
    ctx: &[(String, String)],
    terms: &[Term],
    notes: &str,
    text: &str,
    on_partial: impl Fn(&str),
) -> Result<String, String> {
    let template = Template::for_config(cfg);
    let (temperature, top_p) = template.sampling();
    let mut resp = match template {
        Template::Plamo { lang } => {
            let prompt = pfml(ctx, terms, notes, text, lang);
            // llama.cpp / LM Studio：OpenAI 兼容的 completions 接口原样接收提示词
            let openai = json!({
                "model": cfg.model,
                "prompt": prompt,
                "temperature": temperature,
                "stop": PLAMO_STOP,
                "stream": true,
            });
            match post(client, cfg, endpoint(&cfg.base_url, "completions"), &openai).await {
                Ok(resp) => resp,
                Err(first) => {
                    // Ollama 的 /v1/completions 仍会套 GGUF 内嵌的模板，拒收带 PFML 标记的提示词；
                    // 改走它的原生接口，raw 模式不套模板
                    let root = cfg.base_url.trim().trim_end_matches('/').trim_end_matches("/v1");
                    let ollama = json!({
                        "model": cfg.model,
                        "prompt": prompt,
                        "raw": true,
                        "stream": true,
                        "options": { "temperature": temperature, "stop": PLAMO_STOP },
                    });
                    post(client, cfg, endpoint(root, "api/generate"), &ollama).await.map_err(|_| first)?
                }
            }
        }
        _ => {
            let body = json!({
                "model": cfg.model,
                "messages": messages(cfg, ctx, terms, notes, text),
                "temperature": temperature,
                "top_p": top_p,
                "stream": true,
            });
            post(client, cfg, endpoint(&cfg.base_url, "chat/completions"), &body).await?
        }
    };

    // 流式输出：OpenAI 兼容接口是 SSE，一行一个 `data: {...}`，以 `data: [DONE]` 结束；
    // Ollama 原生接口一行一个 JSON。个别服务无视 stream 直接回整段 JSON，也一并兼容。
    let polish = |s: &str| match template {
        Template::Plamo { .. } => restore_quotes(text, s),
        _ => s.to_string(),
    };
    let mut buf: Vec<u8> = Vec::new();
    let mut out = String::new();
    let mut shown = String::new();
    while let Some(chunk) = resp.chunk().await.map_err(describe)? {
        buf.extend_from_slice(&chunk);
        while let Some(nl) = buf.iter().position(|&b| b == b'\n') {
            let line: Vec<u8> = buf.drain(..=nl).collect();
            let line = String::from_utf8_lossy(&line);
            if let Some(delta) = stream_delta(line.trim()) {
                out += &delta;
                let now = polish(clean(&out, false));
                if now != shown && !now.is_empty() {
                    shown = now;
                    on_partial(&shown);
                }
            }
        }
    }
    if out.is_empty() {
        // 不是流：按普通响应解析剩下的整段
        let v: Value = serde_json::from_slice(&buf).map_err(|e| format!("响应不是 JSON：{e}"))?;
        out = text_of(&v).ok_or("响应里没有译文")?.to_string();
    }
    Ok(polish(clean(&out, true)))
}

/// PLaMo 会把 `名「台词」` 改写成 `名：“台词。”`，这里照原文的格式改回来，和其他模型的译文保持一致。
/// 只处理整句就是一句台词的情况。流式的半截输出先换开头，收尾的引号出来后再换结尾。
fn restore_quotes(src: &str, out: &str) -> String {
    const NOT_NAME: &[char] = &['，', '。', '！', '？', '…', '“', '”', '「', '」', '\n'];
    let Some((name, line)) = src.trim().split_once('「') else { return out.into() };
    let Some(line) = line.strip_suffix('」') else { return out.into() };
    let Some((who, rest)) = out.split_once('“') else { return out.into() };
    let who = who.trim_end().trim_end_matches(['：', ':']);
    // 引号前面只能是说话人：原文有名字译文也得有，原文没有译文就该直接以引号开头
    if name.contains(NOT_NAME) || who.contains(NOT_NAME) || name.is_empty() != who.is_empty() {
        return out.into();
    }
    match rest.strip_suffix('”') {
        Some(body) => {
            // 原文台词末尾没有句号，译文也不加
            let body = if line.ends_with('。') { body } else { body.strip_suffix('。').unwrap_or(body) };
            format!("{who}「{body}」")
        }
        None => format!("{who}「{rest}"),
    }
}

/// 发请求；非 2xx 时把服务端给的错误信息带出来
async fn post(
    client: &reqwest::Client,
    cfg: &TranslatorConfig,
    url: String,
    body: &Value,
) -> Result<reqwest::Response, String> {
    let resp = authed(client.post(url), &cfg.api_key).json(body).send().await.map_err(describe)?;
    let status = resp.status();
    if status.is_success() {
        return Ok(resp);
    }
    let v: Value = resp.json().await.unwrap_or_default();
    // OpenAI 兼容接口是 {"error":{"message":…}}，Ollama 原生接口是 {"error":"…"}
    let msg = v
        .pointer("/error/message")
        .or_else(|| v.get("error"))
        .and_then(Value::as_str)
        .unwrap_or("");
    Err(format!("HTTP {status} {msg}"))
}

/// 从一行流式输出里取出增量文本
fn stream_delta(line: &str) -> Option<String> {
    let data = line.strip_prefix("data:").unwrap_or(line).trim();
    if data.is_empty() || data == "[DONE]" {
        return None;
    }
    let v: Value = serde_json::from_str(data).ok()?;
    text_of(&v).map(String::from)
}

/// chat 接口、completions 接口、Ollama 原生接口各把文本放在不同位置
fn text_of(v: &Value) -> Option<&str> {
    ["/choices/0/delta/content", "/choices/0/message/content", "/choices/0/text", "/response"]
        .iter()
        .find_map(|p| v.pointer(p).and_then(Value::as_str))
}

/// 去掉思考过程和复述的提示词。`done` 为假时是半截输出：还在 <think> 里就什么都不显示。
fn clean(s: &str, done: bool) -> &str {
    if !done && s.trim_start().starts_with("<think>") && !s.contains("</think>") {
        return "";
    }
    strip_echo(strip_think(s)).trim()
}

/// 小模型偶尔会把历史和指令一起复述出来。指令句只会出现在提示词里，
/// 一旦在输出中看到它，真正的译文只可能在它后面。
fn strip_echo(s: &str) -> &str {
    const MARK: &str = "翻译成简体中文：";
    match s.rfind(MARK) {
        Some(i) => &s[i + MARK.len()..],
        None => s,
    }
}

/// 推理模型（Qwen3、DeepSeek-R1 等）会把思考过程包在 <think> 里一并返回。
fn strip_think(s: &str) -> &str {
    match s.find("</think>") {
        Some(i) => &s[i + "</think>".len()..],
        None => s,
    }
}

fn describe(e: reqwest::Error) -> String {
    if e.is_connect() {
        "连不上翻译服务，确认它已启动、地址正确".into()
    } else if e.is_timeout() {
        "翻译超时".into()
    } else {
        e.to_string()
    }
}

/// 列出服务上可用的模型。
pub async fn list_models(base_url: &str, api_key: &str) -> Result<Vec<String>, String> {
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(5))
        .build()
        .map_err(|e| e.to_string())?;
    let resp = authed(client.get(endpoint(base_url, "models")), api_key)
        .send()
        .await
        .map_err(describe)?;
    let status = resp.status();
    if !status.is_success() {
        return Err(format!("HTTP {status}"));
    }
    let v: Value = resp.json().await.map_err(|e| format!("响应不是 JSON：{e}"))?;
    let mut ids: Vec<String> = v["data"]
        .as_array()
        .map(|a| a.iter().filter_map(|m| m["id"].as_str().map(String::from)).collect())
        .unwrap_or_default();
    ids.sort();
    Ok(ids)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cfg(model: &str) -> TranslatorConfig {
        TranslatorConfig {
            enabled: true,
            base_url: "http://x/v1/".into(),
            model: model.into(),
            api_key: String::new(),
            target: "简体中文".into(),
            context: 2,
            summary_model: String::new(),
        }
    }

    #[test]
    fn notes_go_to_plamo_context_and_generic_system_only() {
        let p = pfml(&[], &[], "蓮：女，主角", "こんにちは", "zh-hans");
        assert!(p.starts_with("<|plamo:tag|>dataset<|plamo:msg|>translation<|plamo:tag|>context<|plamo:msg|>蓮：女，主角<|plamo:tag|>input"));
        let generic = messages(&cfg("qwen3:14b"), &[], &[], "蓮：女，主角", "こんにちは");
        assert!(generic[0]["content"].as_str().unwrap().contains("蓮：女，主角"));
        let sakura = messages(&cfg("sakura-galtransl-14b-v3.8"), &[], &[], "蓮：女，主角", "こんにちは");
        assert!(!sakura.iter().any(|m| m["content"].as_str().unwrap().contains("蓮：女")));
    }

    #[test]
    fn summary_output_is_parsed_and_terms_checked_against_source() {
        let recent = vec![("蓮「千明さん」".to_string(), "莲「千明先生」".to_string())];
        let out = r#"<think>嗯</think>```json
{"notes": " 蓮：女。 ", "terms": [
  {"source": "千明さん", "target": "千明先生", "note": "男，主角"},
  {"source": "忍", "target": "忍"},
  {"source": "", "target": "x"}
]}
```"#;
        let (notes, terms) = parse_summary(out, &recent).unwrap();
        assert_eq!(notes, "蓮：女。");
        assert_eq!(terms.len(), 1, "原文里没出现的「忍」和空词条都不要");
        assert_eq!(terms[0].line(), "千明さん->千明先生 #男，主角");
        assert!(parse_summary("没有 JSON", &recent).is_err());
    }

    #[test]
    fn auto_terms_are_names_only() {
        for name in ["誠くん", "乙女ちゃん", "西園寺さん", "桂", "炬燵堂", "エリカ"] {
            assert!(looks_like_name(name), "{name}");
        }
        for word in ["いいっ", "しちゃったね", "痛いよな", "平気か", "くん"] {
            assert!(!looks_like_name(word), "{word}");
        }
    }

    #[test]
    fn parses_sse_lines() {
        assert_eq!(
            stream_delta(r#"data: {"choices":[{"delta":{"content":"你好"}}]}"#).as_deref(),
            Some("你好")
        );
        assert_eq!(stream_delta("data: [DONE]"), None);
        assert_eq!(stream_delta(": keep-alive"), None);
    }

    #[test]
    fn parses_completions_and_ollama_lines() {
        assert_eq!(stream_delta(r#"data: {"choices":[{"text":"莲"}]}"#).as_deref(), Some("莲"));
        assert_eq!(stream_delta(r#"{"response":"莲","done":false}"#).as_deref(), Some("莲"));
    }

    fn terms() -> Vec<Term> {
        vec![
            Term { source: "蓮さん".into(), target: "莲小姐".into(), note: "女主角".into() },
            Term { source: "炬燵堂".into(), target: "暖桌堂".into(), note: String::new() },
        ]
    }

    #[test]
    fn galtransl_glossary_follows_model_card() {
        let ctx = vec![("おはよう".into(), "早上好".into())];
        let m = messages(&cfg("sakura-galtransl-14b-v3.8"), &ctx, &terms(), "", "蓮さんと炬燵堂へ");
        assert_eq!(
            m[1]["content"],
            "历史翻译：早上好\n\n参考以下术语表（可为空，格式为src->dst #备注）：\n蓮さん->莲小姐 #女主角\n炬燵堂->暖桌堂\n\
             根据以上术语表的对应关系和备注，结合历史剧情和上下文，将下面的文本从日文翻译成简体中文：\n蓮さんと炬燵堂へ"
        );
        let m = messages(&cfg("sakura-galtransl-14b-v3.8"), &[], &terms()[1..], "", "炬燵堂");
        assert_eq!(
            m[1]["content"],
            "参考以下术语表（可为空，格式为src->dst #备注）：\n炬燵堂->暖桌堂\n根据以上术语表的对应关系和备注，将下面的文本从日文翻译成简体中文：\n炬燵堂"
        );
    }

    #[test]
    fn sakura_and_generic_glossary() {
        let m = messages(&cfg("sakura-14b-qwen2.5-v1.0"), &[], &terms()[1..], "", "炬燵堂");
        assert_eq!(m[1]["content"], "根据以下术语表（可以为空）：\n炬燵堂->暖桌堂\n将下面的日文文本根据对应关系和备注翻译成中文：炬燵堂");
        let m = messages(&cfg("qwen3:14b"), &[], &terms()[1..], "", "炬燵堂");
        assert!(m[0]["content"].as_str().unwrap().ends_with("\n炬燵堂->暖桌堂"));
    }

    #[test]
    fn plamo_glossary_sits_before_the_last_input() {
        let ctx = vec![("おはよう".into(), "早上好".into())];
        let p = pfml(&ctx, &terms(), "", "蓮さん", "zh-hans");
        assert!(p.contains(
            "早上好<|plamo:tag|>glossary<|plamo:index|>蓮さん<|plamo:item|>莲小姐\
             <|plamo:index|>炬燵堂<|plamo:item|>暖桌堂<|plamo:tag|>input"
        ));
        assert!(!p.contains("女主角"), "PLaMo 没有备注栏");
    }

    #[test]
    fn plamo_quotes_follow_the_source() {
        let r = restore_quotes;
        assert_eq!(r("蓮「私は本は読みません」", "莲：“我不读书。”"), "莲「我不读书」");
        // 31B 有时连冒号也不加
        assert_eq!(r("美月「こ、んな……楽しいの」", "美月“让……你很开心吗”"), "美月「让……你很开心吗」");
        // 原文有句号就保留
        assert_eq!(r("忍「おや。」", "忍：“哎呀。”"), "忍「哎呀。」");
        assert_eq!(r("「そうだね」", "“是啊。”"), "「是啊」");
        // 流式的半截输出
        assert_eq!(r("千明「えっ？」", "千明：“诶"), "千明「诶");
        assert_eq!(r("千明「えっ？」", "千明"), "千明");
        // 不是台词、或引号在句中，都原样不动
        assert_eq!(r("あるのは古びた本だけだ。", "只有“陈旧”的书。"), "只有“陈旧”的书。");
        assert_eq!(r("蓮「行こう」", "她说，“走吧”"), "她说，“走吧”");
        assert_eq!(r("「行こう」", "莲：“走吧”"), "莲：“走吧”");
    }

    #[test]
    fn plamo_target_becomes_language_code() {
        let mut c = cfg("hf.co/pfnet/plamo-3-translate-8b-GGUF:Q4_K_M");
        assert_eq!(Template::for_config(&c), Template::Plamo { lang: "zh-hans" });
        c.target = "English".into();
        assert_eq!(Template::for_config(&c), Template::Plamo { lang: "en" });
        c.target = "Deutsch".into();
        assert_eq!(Template::for_config(&c), Template::Generic);
    }

    #[test]
    fn plamo_prompt_matches_official_template() {
        let ctx = vec![("おはよう".into(), "早上好".into())];
        assert_eq!(
            pfml(&ctx, &[], "", "こんにちは", "zh-hans"),
            "<|plamo:tag|>dataset<|plamo:msg|>translation\
             <|plamo:tag|>input<|plamo:key|>lang<|plamo:val|>ja<|plamo:msg|>おはよう\
             <|plamo:tag|>output<|plamo:key|>lang<|plamo:val|>zh-hans<|plamo:msg|>早上好\
             <|plamo:tag|>input<|plamo:key|>lang<|plamo:val|>ja<|plamo:msg|>こんにちは\
             <|plamo:tag|>output<|plamo:key|>lang<|plamo:val|>zh-hans<|plamo:msg|>"
        );
    }

    #[test]
    fn hides_unfinished_reasoning() {
        assert_eq!(clean("<think>嗯", false), "");
        assert_eq!(clean("<think>嗯</think>\n你", false), "你");
    }

    #[test]
    fn strips_reasoning() {
        assert_eq!(strip_think("<think>嗯……</think>\n你好"), "\n你好");
        assert_eq!(strip_think("你好"), "你好");
    }

    #[test]
    fn joins_endpoint_without_double_slash() {
        assert_eq!(endpoint("http://x/v1/", "models"), "http://x/v1/models");
    }

    #[test]
    fn context_becomes_alternating_turns() {
        let ctx = vec![("おはよう".into(), "早上好".into())];
        let m = messages(&cfg("qwen3:14b"), &ctx, &[], "", "こんにちは");
        let roles: Vec<_> = m.iter().map(|x| x["role"].as_str().unwrap()).collect();
        assert_eq!(roles, ["system", "user", "assistant", "user"]);
        assert!(m[0]["content"].as_str().unwrap().contains("简体中文"));
    }

    #[test]
    fn galtransl_puts_history_into_one_user_message() {
        let ctx = vec![("おはよう".into(), "早上好".into()), ("うん".into(), "嗯".into())];
        let m = messages(&cfg("sakura-galtransl-14b-v3.8"), &ctx, &[], "", "こんにちは");
        assert_eq!(m.len(), 2);
        let u = m[1]["content"].as_str().unwrap();
        assert_eq!(u, "历史翻译：早上好
嗯

结合历史剧情和上下文，将下面的文本从日文翻译成简体中文：
こんにちは");
    }

    #[test]
    fn galtransl_without_history_is_just_the_instruction() {
        let m = messages(&cfg("galtransl-v4-4b"), &[], &[], "", "こんにちは");
        assert_eq!(m[1]["content"], "将下面的文本从日文翻译成简体中文：
こんにちは");
    }

    #[test]
    fn other_targets_fall_back_to_generic_prompt() {
        let mut c = cfg("sakura-galtransl-14b-v3.8");
        c.target = "English".into();
        assert_eq!(Template::for_config(&c), Template::Generic);
        assert!(messages(&c, &[], &[], "", "こんにちは")[0]["content"].as_str().unwrap().contains("English"));
    }

    #[test]
    fn sakura_v15_uses_galtransl_layout() {
        assert_eq!(Template::of("sakura-14b-qwen3-v1.5"), Template::GalTransl { v15: true });
        assert_eq!(Template::of("sakura-14b-qwen2.5-v1.0"), Template::Sakura);
    }

    #[test]
    fn strips_echoed_prompt() {
        let echoed = "千明「那可不行」 参考以下术语表： 根据以上术语表，将下面的文本从日文翻译成简体中文： 莲「啊……」";
        assert_eq!(strip_echo(echoed).trim(), "莲「啊……」");
        assert_eq!(strip_echo("莲「啊……」"), "莲「啊……」");
    }

    #[test]
    fn sakura_uses_its_own_template() {
        let m = messages(&cfg("sakura-14b-qwen2.5-v1.0"), &[], &[], "", "こんにちは");
        assert_eq!(m[1]["content"], "将下面的日文文本翻译成中文：こんにちは");
    }
}
