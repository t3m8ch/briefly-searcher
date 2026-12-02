//! Что показать по сводке: состояние загрузчика и журнал событий.

use briefly_searcher_storage::{AdminSummary, LaravelAdminSummary, NormalizationFreshness};
use chrono::{DateTime, SecondsFormat, TimeDelta, Utc};

use crate::feed_timing::FeedTiming;
use serde::{Serialize, Serializer};

/// Сводка в виде, готовом для шаблона.
#[derive(Serialize)]
pub(super) struct StatusView {
    now: Moment,
    loader: LoaderView,
    normalizer: NormalizerView,
    history: HistoryView,
    /// «21 902 сообщения».
    raw_posts: String,
    /// `None`, пока первый проход не завершён.
    newest_fetched_id: Option<String>,
    /// События позже `now`, от дальних к ближним.
    future: Vec<Event>,
    /// События не позже `now`, от свежих к старым.
    past: Vec<Event>,
}

/// Момент времени: UTC для `<time datetime>` и текста, подсказка относительно `now`.
#[derive(Serialize)]
struct Moment {
    iso: String,
    utc: String,
    relative: String,
}

/// Цвет кружка и слова состояния.
#[derive(Clone, Copy)]
enum Tone {
    Ok,
    Warn,
    Bad,
    Idle,
}

impl Tone {
    /// CSS-класс цвета.
    fn class(self) -> &'static str {
        match self {
            Tone::Ok => "t-ok",
            Tone::Warn => "t-warn",
            Tone::Bad => "t-bad",
            Tone::Idle => "t-dim",
        }
    }
}

impl Serialize for Tone {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.class())
    }
}

/// Состояние загрузчика: слово в заголовке и пояснение одной фразой.
#[derive(Serialize)]
struct LoaderView {
    tone: Tone,
    title: &'static str,
    why: &'static str,
}

/// Строка про загрузку истории: «Первый проход: дошёл до ID N — …».
#[derive(Serialize)]
struct HistoryView {
    label: &'static str,
    main: String,
    detail: String,
}

impl HistoryView {
    fn new(newest_fetched_id: Option<i64>, pass_reached_id: Option<i64>) -> Self {
        // Процента нет: полный объём истории заранее неизвестен.
        match (newest_fetched_id, pass_reached_id) {
            (None, None) => Self {
                label: "История",
                main: "не начата".to_owned(),
                detail: "загрузка ещё не начиналась".to_owned(),
            },
            (None, Some(reached)) => Self {
                label: "Первый проход",
                main: format!("дошёл до ID {}", group_digits(reached)),
                detail: "сколько осталось до начала канала — неизвестно".to_owned(),
            },
            (Some(newest), Some(reached)) => Self {
                label: "История",
                main: format!("загружена до ID {}", group_digits(newest)),
                detail: format!("проход за новыми дошёл до ID {}", group_digits(reached)),
            },
            (Some(newest), None) => Self {
                label: "История",
                main: format!("загружена до ID {}", group_digits(newest)),
                detail: "незавершённого прохода нет".to_owned(),
            },
        }
    }
}

/// Событие журнала: над линией «сейчас» — будущее, под ней — прошлое.
#[derive(Serialize)]
struct Event {
    at: Moment,
    what: &'static str,
    tone: Tone,
    /// Строка `└ …` под событием.
    note: Option<Note>,
}

/// Пояснение под событием: текст ошибки или «загрузчик молчит».
#[derive(Serialize)]
struct Note {
    text: String,
    tone: Tone,
}

impl StatusView {
    pub(super) fn for_queue(
        mut snapshot: LaravelAdminSummary,
        timing: &FeedTiming,
        channel: &str,
    ) -> Self {
        let summary = &mut snapshot.common;
        let now = summary.now;
        let deadlines = timing.deadlines(snapshot.feed_schedule);
        if let Some(failure) = snapshot.feed_failure
            && summary
                .last_error_at
                .is_none_or(|at| failure.failed_at >= at)
        {
            summary.last_error_at = Some(failure.failed_at);
            summary.last_error = Some(failure.error);
        }
        let error_current = summary.last_error_at.is_some_and(|at| {
            summary
                .last_successful_request_at
                .is_none_or(|success| success <= at)
        });
        let queued = |tone, title, why| LoaderView { tone, title, why };
        let due_at = deadlines.due_at();
        let loader = if deadlines.telegram.is_some_and(|at| at > now) {
            queued(
                Tone::Warn,
                "пауза Telegram",
                "До окончания FLOOD_WAIT запросов к Telegram не будет.",
            )
        } else if snapshot.feed_reserved_at.is_some_and(|at| {
            (now - at)
                .to_std()
                .is_ok_and(|age| age < laravel::queue::LEASE)
        }) {
            queued(
                Tone::Ok,
                "задача выполняется",
                "Воркер взял задачу загрузки из очереди.",
            )
        } else if error_current {
            queued(
                Tone::Bad,
                "ошибка загрузки",
                "После ошибки ещё не было успешного запроса. Планировщик проверит, пора ли повторить задачу.",
            )
        } else if due_at.is_some_and(|at| at > now) {
            if due_at == deadlines.poll {
                queued(
                    Tone::Idle,
                    "пауза между проходами",
                    "Проход завершён. Следующий начнётся после интервала опроса.",
                )
            } else {
                queued(
                    Tone::Idle,
                    "пауза между запросами",
                    "Следующий запрос ждёт окончания настроенной паузы.",
                )
            }
        } else if snapshot.feed_queued {
            queued(
                Tone::Idle,
                "задача в очереди",
                "Загрузка ждёт свободного воркера.",
            )
        } else if summary.pass_reached_id.is_some() {
            queued(
                Tone::Idle,
                "ждёт продолжения",
                "Прогресс сохранён. Проход продолжится с сохранённой границы.",
            )
        } else {
            queued(
                Tone::Idle,
                "ждёт планировщика",
                "Сейчас нет задачи загрузки в очереди.",
            )
        };
        let next_request_at = due_at.filter(|at| *at > now && Some(*at) != deadlines.telegram);
        let mut view = Self::build(summary, channel, loader, next_request_at);
        let freshness = NormalizationFreshness {
            newest_fetched_id: summary.newest_fetched_id,
            normalized_up_to: summary.normalized_up_to,
            rules_version: snapshot.normalization_rules_version,
        };
        view.normalizer.publication_status = freshness.normalized_up_to.map(|_| {
            if freshness.is_current(crate::normalizer::RULES_VERSION) {
                "Опубликован свежий результат."
            } else {
                "Опубликованный результат требует пересчёта."
            }
        });
        // При равном времени оставляем безопасную диагностику приложения;
        // у таймаута воркера своей записи в normalizer_state нет.
        if let Some(failure) = snapshot.normalization_failure.as_ref()
            && summary
                .normalizer_error_at
                .is_none_or(|at| failure.failed_at > at)
        {
            view.normalizer.error = Some(failure.error.clone());
            view.normalizer.error_at = Some(Moment::new(failure.failed_at, now));
        }
        let latest_error_at = summary.normalizer_error_at.max(
            snapshot
                .normalization_failure
                .as_ref()
                .map(|failure| failure.failed_at),
        );
        let published_at = snapshot.normalization_published_at.or_else(|| {
            summary
                .normalized_up_to
                .and(summary.normalizer_recalculation_started_at)
        });
        if latest_error_at.is_some_and(|at| published_at.is_some_and(|published| published > at)) {
            view.normalizer.error = None;
            view.normalizer.error_at = None;
        }
        view
    }

    fn build(
        summary: &AdminSummary,
        channel: &str,
        loader: LoaderView,
        next_request_at: Option<DateTime<Utc>>,
    ) -> Self {
        let now = summary.now;
        let pause_active = summary.flood_wait_until.is_some_and(|until| until > now);
        // Загрузчик не очищает last_error; ошибка прошла, если после неё был успешный запрос.
        let error_past = match (summary.last_error_at, summary.last_successful_request_at) {
            (Some(error_at), Some(success_at)) => success_at > error_at,
            _ => false,
        };
        let mut events = Vec::new();
        if let Some(at) = next_request_at {
            events.push(JournalEvent::new(
                at,
                "Можно отправить следующий запрос к Telegram",
                Tone::Idle,
            ));
        }
        if let Some(until) = summary.flood_wait_until.filter(|_| pause_active) {
            events.push(JournalEvent::new(
                until,
                "Закончится пауза Telegram (FLOOD_WAIT)",
                Tone::Warn,
            ));
        }
        if let Some(at) = summary.last_successful_request_at {
            events.push(JournalEvent::new(
                at,
                "Успешный запрос к Telegram",
                Tone::Ok,
            ));
        }
        if let (Some(error), Some(at)) = (&summary.last_error, summary.last_error_at) {
            let (what, tone) = if error_past {
                ("Ошибка — после неё были успешные запросы", Tone::Idle)
            } else {
                ("Ошибка", Tone::Bad)
            };
            events.push(JournalEvent {
                note: Some(Note {
                    text: error.clone(),
                    tone,
                }),
                ..JournalEvent::new(at, what, tone)
            });
        }

        // Журнал от будущего к прошлому; линия «сейчас» делит его на две части.
        events.sort_by_key(|event| std::cmp::Reverse(event.at));
        let (future, past) = events.into_iter().partition(|event| event.at > now);
        let into_view = |events: Vec<JournalEvent>| {
            events
                .into_iter()
                .map(|event| Event {
                    at: Moment::new(event.at, now),
                    what: event.what,
                    tone: event.tone,
                    note: event.note,
                })
                .collect()
        };

        Self {
            now: Moment::new(now, now),
            normalizer: NormalizerView::new(summary, channel),
            loader,
            history: HistoryView::new(summary.newest_fetched_id, summary.pass_reached_id),
            raw_posts: format!(
                "{} {}",
                group_digits(summary.raw_posts_count),
                plural(
                    summary.raw_posts_count,
                    ["сообщение", "сообщения", "сообщений"]
                ),
            ),
            newest_fetched_id: summary.newest_fetched_id.map(group_digits),
            future: into_view(future),
            past: into_view(past),
        }
    }
}

/// Диагностика нормализатора без управляющих действий.
#[derive(Serialize)]
struct NormalizerView {
    publication_status: Option<&'static str>,
    heartbeat: Option<Moment>,
    error: Option<String>,
    error_at: Option<Moment>,
    ready: bool,
    boundary: Option<String>,
    lag: Option<String>,
    recalculation: Option<Moment>,
    duration: Option<String>,
    posts: String,
    excluded: String,
    single: String,
    complete: String,
    incomplete: String,
    articles: Vec<IncompleteArticleView>,
}

#[derive(Serialize)]
struct IncompleteArticleView {
    title: String,
    parts: Vec<ArticlePartView>,
}

#[derive(Serialize)]
struct ArticlePartView {
    id: i64,
    url: String,
}

impl NormalizerView {
    fn new(summary: &AdminSummary, channel: &str) -> Self {
        Self {
            publication_status: None,
            articles: summary
                .incomplete_articles
                .0
                .iter()
                .map(|article| IncompleteArticleView {
                    title: article
                        .title
                        .clone()
                        .unwrap_or_else(|| format!("Статья {}", article.id)),
                    parts: article
                        .part_ids
                        .iter()
                        .map(|&id| ArticlePartView {
                            id,
                            url: format!("https://t.me/{channel}/{id}"),
                        })
                        .collect(),
                })
                .collect(),
            heartbeat: summary
                .normalizer_heartbeat_at
                .map(|at| Moment::new(at, summary.now)),
            error: summary.normalizer_error.clone(),
            error_at: summary
                .normalizer_error_at
                .map(|at| Moment::new(at, summary.now)),
            ready: summary.normalized_up_to.is_some(),
            boundary: summary.normalized_up_to.map(group_digits),
            lag: summary.newest_fetched_id.map(|newest| {
                group_digits(
                    newest
                        .saturating_sub(summary.normalized_up_to.unwrap_or(0))
                        .max(0),
                )
            }),
            recalculation: summary
                .normalizer_recalculation_started_at
                .map(|at| Moment::new(at, summary.now)),
            duration: summary
                .normalizer_recalculation_duration_ms
                .map(|ms| format!("{} мс", group_digits(ms))),
            posts: group_digits(summary.posts_count),
            excluded: group_digits(summary.excluded_blocks_count),
            single: group_digits(summary.single_articles_count),
            complete: group_digits(summary.complete_articles_count),
            incomplete: group_digits(summary.incomplete_articles_count),
        }
    }
}

/// Событие журнала, пока время ещё не отформатировано относительно `now`.
struct JournalEvent {
    at: DateTime<Utc>,
    what: &'static str,
    tone: Tone,
    note: Option<Note>,
}

impl JournalEvent {
    fn new(at: DateTime<Utc>, what: &'static str, tone: Tone) -> Self {
        Self {
            at,
            what,
            tone,
            note: None,
        }
    }
}

impl Moment {
    fn new(at: DateTime<Utc>, now: DateTime<Utc>) -> Self {
        Self {
            iso: at.to_rfc3339_opts(SecondsFormat::Secs, true),
            utc: at.format("%Y-%m-%d %H:%M:%S UTC").to_string(),
            relative: relative(at - now),
        }
    }
}

/// «5 с назад», «через 47 мин», «7 ч 12 мин назад».
fn relative(delta: TimeDelta) -> String {
    let seconds = delta.num_seconds().unsigned_abs();
    let amount = match seconds {
        0..60 => format!("{seconds} с"),
        60..3600 => format!("{} мин", seconds / 60),
        _ => format!("{} ч {} мин", seconds / 3600, seconds % 3600 / 60),
    };
    if delta > TimeDelta::zero() {
        format!("через {amount}")
    } else {
        format!("{amount} назад")
    }
}

/// Разбивает число на группы по три цифры неразрывным пробелом: «43 870».
fn group_digits(n: i64) -> String {
    let digits = n.unsigned_abs().to_string();
    let mut grouped = String::new();
    for (i, digit) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            grouped.push('\u{a0}');
        }
        grouped.push(digit);
    }
    if n < 0 {
        grouped.insert(0, '-');
    }
    grouped
}

/// Форма слова для числа: [«сообщение», «сообщения», «сообщений»].
fn plural(n: i64, forms: [&'static str; 3]) -> &'static str {
    let n = n.unsigned_abs();
    match (n % 10, n % 100) {
        (_, 11..=14) => forms[2],
        (1, _) => forms[0],
        (2..=4, _) => forms[1],
        _ => forms[2],
    }
}
