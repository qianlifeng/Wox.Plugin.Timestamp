use std::time::{SystemTime, UNIX_EPOCH};
use wox_plugin::{
    export_wox_plugin, Context, CopyParams, InitParams, PluginResult, Query, QueryResponse,
    QueryResult, QueryResultTail, WoxApi, WoxImage, WoxPlugin,
};

const COPY_ICON_SVG: &str = r#"<svg xmlns="http://www.w3.org/2000/svg" width="24" height="24" viewBox="0 0 24 24" fill="none" stroke="var(--wox-theme-icon-color)" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round"><rect x="8" y="8" width="12" height="12" rx="2"/><path d="M16 8V6a2 2 0 0 0-2-2H6a2 2 0 0 0-2 2v8a2 2 0 0 0 2 2h2"/></svg>"#;

// Python datetime supports years 1..=9999; keep the same bounds.
const MIN_UNIX: i64 = -62_135_596_800;
const MAX_UNIX: i64 = 253_402_300_799;

// strptime-style templates tried in order, mirroring the original plugin.
const DATE_FORMATS: &[&str] = &[
    "%Y-%m-%d %H:%M:%S",
    "%Y/%m/%d %H:%M:%S",
    "%Y.%m.%d %H:%M:%S",
    "%Y-%m-%d-%H-%M-%S",
    "%Y-%m-%d %H:%M:%S.%f",
    "%Y/%m/%d %H:%M:%S.%f",
    "%Y-%m-%d %H:%M",
    "%Y/%m/%d %H:%M",
    "%Y-%m-%d",
    "%Y/%m/%d",
    "%Y.%m.%d",
    "%Y年%m月%d日 %H:%M:%S",
    "%Y年%m月%d日 %H:%M",
    "%Y年%m月%d日",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum InputKind {
    Timestamp,
    Datetime,
}

// ---------------------------------------------------------------------------
// Civil date math (proleptic Gregorian, no tz database needed)
// ---------------------------------------------------------------------------

/// Days since 1970-01-01 for a civil date (Howard Hinnant's algorithm).
fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// Civil date (year, month, day) for days since 1970-01-01.
fn civil_from_days(z: i64) -> (i64, i64, i64) {
    let z = z + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    (if m <= 2 { y + 1 } else { y }, m, d)
}

fn is_leap(y: i64) -> bool {
    (y % 4 == 0 && y % 100 != 0) || y % 400 == 0
}

fn days_in_month(y: i64, m: i64) -> i64 {
    match m {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        _ => {
            if is_leap(y) {
                29
            } else {
                28
            }
        }
    }
}

/// Seconds since epoch for a wall-clock time, or None when fields are out of range.
fn civil_to_secs(y: i64, mo: i64, d: i64, h: i64, mi: i64, s: i64) -> Option<i64> {
    if !(1..=9999).contains(&y)
        || !(1..=12).contains(&mo)
        || d < 1
        || d > days_in_month(y, mo)
        || !(0..24).contains(&h)
        || !(0..60).contains(&mi)
        || !(0..60).contains(&s)
    {
        return None;
    }
    Some(days_from_civil(y, mo, d) * 86_400 + h * 3600 + mi * 60 + s)
}

/// Formats `unix + offset` as `YYYY-MM-DD HH:MM:SS`.
fn format_wall(unix: i64, offset: i64) -> String {
    let t = unix + offset;
    let (y, m, d) = civil_from_days(t.div_euclid(86_400));
    let sod = t.rem_euclid(86_400);
    format!(
        "{y:04}-{m:02}-{d:02} {:02}:{:02}:{:02}",
        sod / 3600,
        sod % 3600 / 60,
        sod % 60
    )
}

fn format_local(unix: i64, offset: i64) -> String {
    format_wall(unix, offset)
}

fn format_utc(unix: i64) -> String {
    format_wall(unix, 0)
}

/// Formats like Python's `isoformat(timespec="seconds")` with the local offset.
fn format_iso(unix: i64, offset: i64) -> String {
    let sign = if offset < 0 { '-' } else { '+' };
    let a = offset.abs();
    format!(
        "{}{}{:02}:{:02}",
        format_wall(unix, offset).replacen(' ', "T", 1),
        sign,
        a / 3600,
        a % 3600 / 60
    )
}

// ---------------------------------------------------------------------------
// UTC offset resolution
// ---------------------------------------------------------------------------

/// Parses offsets such as `+08:00`, `-5`, `UTC+8`, `GMT-03:30`, `+0530`, `Z`.
fn parse_offset(text: &str) -> Option<i64> {
    let mut t = text.trim();
    for prefix in ["UTC", "GMT", "utc", "gmt"] {
        if let Some(rest) = t.strip_prefix(prefix) {
            t = rest.trim();
            break;
        }
    }
    if t.is_empty() {
        return if text.trim().is_empty() { None } else { Some(0) };
    }
    if t == "Z" || t == "z" {
        return Some(0);
    }
    let (sign, rest) = match t.as_bytes()[0] {
        b'+' => (1, &t[1..]),
        b'-' => (-1, &t[1..]),
        _ => (1, t),
    };
    let (h, m) = if let Some((h, m)) = rest.split_once(':') {
        (h.parse::<i64>().ok()?, m.parse::<i64>().ok()?)
    } else if rest.len() > 2 && rest.chars().all(|c| c.is_ascii_digit()) {
        let (h, m) = rest.split_at(rest.len() - 2);
        (h.parse().ok()?, m.parse().ok()?)
    } else {
        (rest.parse::<i64>().ok()?, 0)
    };
    if !(0..=14).contains(&h) || !(0..60).contains(&m) {
        return None;
    }
    Some(sign * (h * 3600 + m * 60))
}

/// Setting first, then the TZ env var (POSIX `UTC-8` signs are not supported), else UTC.
fn resolve_offset(setting: &str, env_tz: Option<&str>) -> i64 {
    if let Some(v) = parse_offset(setting) {
        return v;
    }
    env_tz.and_then(parse_offset).unwrap_or(0)
}

// ---------------------------------------------------------------------------
// Parsing
// ---------------------------------------------------------------------------

/// Reads 1..=max ASCII digits at `*pos`.
fn take_digits(b: &[u8], pos: &mut usize, min: usize, max: usize) -> Option<i64> {
    let start = *pos;
    while *pos < b.len() && *pos - start < max && b[*pos].is_ascii_digit() {
        *pos += 1;
    }
    if *pos - start < min {
        return None;
    }
    std::str::from_utf8(&b[start..*pos]).ok()?.parse().ok()
}

/// Matches a strptime-like template; returns wall-clock seconds.
fn match_template(fmt: &str, text: &str) -> Option<i64> {
    let f = fmt.as_bytes();
    let t = text.as_bytes();
    let (mut fi, mut ti) = (0, 0);
    let (mut y, mut mo, mut d, mut h, mut mi, mut s) = (1970, 1, 1, 0, 0, 0);
    while fi < f.len() {
        if f[fi] == b'%' && fi + 1 < f.len() {
            match f[fi + 1] {
                b'Y' => y = take_digits(t, &mut ti, 4, 4)?,
                b'm' => mo = take_digits(t, &mut ti, 1, 2)?,
                b'd' => d = take_digits(t, &mut ti, 1, 2)?,
                b'H' => h = take_digits(t, &mut ti, 1, 2)?,
                b'M' => mi = take_digits(t, &mut ti, 1, 2)?,
                b'S' => s = take_digits(t, &mut ti, 1, 2)?,
                b'f' => {
                    take_digits(t, &mut ti, 1, 6)?;
                }
                _ => return None,
            }
            fi += 2;
        } else if f[fi] == b' ' {
            let start = ti;
            while ti < t.len() && t[ti].is_ascii_whitespace() {
                ti += 1;
            }
            if ti == start {
                return None;
            }
            fi += 1;
        } else {
            // Literal run (may be multi-byte UTF-8 such as 年).
            let end = (fi + 1..=f.len())
                .find(|&e| e == f.len() || f[e] == b'%' || f[e] == b' ')
                .unwrap_or(f.len());
            let lit = &f[fi..end];
            if t.len() < ti + lit.len() || &t[ti..ti + lit.len()] != lit {
                return None;
            }
            ti += lit.len();
            fi = end;
        }
    }
    if ti != t.len() {
        return None;
    }
    civil_to_secs(y, mo, d, h, mi, s)
}

/// Parses an ISO-8601-like string (like Python's `fromisoformat`).
/// Returns (wall seconds, explicit offset if present).
fn parse_iso(text: &str) -> Option<(i64, Option<i64>)> {
    let b = text.as_bytes();
    let mut p = 0;
    let y = take_digits(b, &mut p, 4, 4)?;
    let dashed = b.get(p) == Some(&b'-');
    if dashed {
        p += 1;
    }
    let mo = take_digits(b, &mut p, 2, 2)?;
    if dashed {
        if b.get(p) != Some(&b'-') {
            return None;
        }
        p += 1;
    }
    let d = take_digits(b, &mut p, 2, 2)?;
    let (mut h, mut mi, mut s) = (0, 0, 0);
    let mut offset = None;
    if p < b.len() {
        if b[p] != b'T' && b[p] != b' ' {
            return None;
        }
        p += 1;
        h = take_digits(b, &mut p, 2, 2)?;
        let colon = b.get(p) == Some(&b':');
        if colon {
            p += 1;
            mi = take_digits(b, &mut p, 2, 2)?;
            if b.get(p) == Some(&b':') {
                p += 1;
                s = take_digits(b, &mut p, 2, 2)?;
            }
        } else if p < b.len() && b[p].is_ascii_digit() {
            mi = take_digits(b, &mut p, 2, 2)?;
            if p < b.len() && b[p].is_ascii_digit() {
                s = take_digits(b, &mut p, 2, 2)?;
            }
        }
        if b.get(p) == Some(&b'.') || b.get(p) == Some(&b',') {
            p += 1;
            take_digits(b, &mut p, 1, 9)?;
        }
        if p < b.len() {
            offset = Some(parse_offset(&text[p..]).filter(|_| matches!(b[p], b'+' | b'-' | b'Z'))?);
        }
    }
    Some((civil_to_secs(y, mo, d, h, mi, s)?, offset))
}

/// Parses a decimal Unix timestamp, auto-detecting s / ms / us / ns by magnitude.
fn parse_timestamp(text: &str) -> Option<i64> {
    let digits = text.strip_prefix('-').unwrap_or(text);
    let (int_part, frac_part) = match digits.split_once('.') {
        Some((i, f)) => (i, Some(f)),
        None => (digits, None),
    };
    let ok = |s: &str| !s.is_empty() && s.bytes().all(|c| c.is_ascii_digit());
    if !ok(int_part) || frac_part.is_some_and(|f| !ok(f)) {
        return None;
    }
    let value: f64 = text.parse().ok()?;
    let m = value.abs();
    let seconds = if m >= 1e17 {
        value / 1e9
    } else if m >= 1e14 {
        value / 1e6
    } else if m >= 1e11 {
        value / 1e3
    } else {
        value
    };
    let unix = seconds.floor();
    if !(MIN_UNIX as f64..=MAX_UNIX as f64).contains(&unix) {
        return None;
    }
    Some(unix as i64)
}

/// Parses user input into a Unix timestamp; wall-clock inputs use `offset`.
fn parse_input(text: &str, offset: i64) -> Option<(i64, InputKind)> {
    let normalized = text
        .trim()
        .replace('：', ":")
        .replace(',', "")
        .replace('_', "");
    if let Some(unix) = parse_timestamp(&normalized) {
        return Some((unix, InputKind::Timestamp));
    }

    let iso = match normalized.strip_suffix('Z') {
        Some(rest) if normalized.matches('T').count() == 1 => format!("{rest}+00:00"),
        _ => normalized.clone(),
    };
    if let Some((wall, off)) = parse_iso(&iso) {
        let unix = wall - off.unwrap_or(offset);
        if (MIN_UNIX..=MAX_UNIX).contains(&unix) {
            return Some((unix, InputKind::Datetime));
        }
    }
    DATE_FORMATS
        .iter()
        .find_map(|f| match_template(f, &normalized))
        .map(|wall| (wall - offset, InputKind::Datetime))
}

// ---------------------------------------------------------------------------
// Relative time
// ---------------------------------------------------------------------------

fn relative_label(amount: i64, zh_unit: &str, en_unit: &str, future: bool, zh: bool) -> String {
    if zh {
        return format!("{amount} {zh_unit}{}", if future { "后" } else { "前" });
    }
    let unit = if amount == 1 {
        en_unit.to_string()
    } else {
        format!("{en_unit}s")
    };
    if future {
        format!("in {amount} {unit}")
    } else {
        format!("{amount} {unit} ago")
    }
}

/// Human readable distance between `now` and `moment` (Unix seconds).
fn relative_text(now: i64, moment: i64, zh: bool) -> String {
    let delta = now - moment;
    let future = delta < 0;
    let secs = delta.abs();
    if secs < 5 {
        return if zh { "刚刚" } else { "just now" }.to_string();
    }
    if secs < 60 {
        return relative_label(secs, "秒", "second", future, zh);
    }
    if secs < 3600 {
        return relative_label(secs / 60, "分钟", "minute", future, zh);
    }
    if secs < 86_400 {
        return relative_label(secs / 3600, "小时", "hour", future, zh);
    }
    relative_label(secs / 86_400, "天", "day", future, zh)
}

// ---------------------------------------------------------------------------
// Result model (pure data, converted to QueryResult by the plugin)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
struct Row {
    value: String,
    subtitle: &'static str,
    score: i64,
    tail: String,
}

fn row(value: String, subtitle: &'static str, score: i64, tail: &str) -> Row {
    Row {
        value,
        subtitle,
        score,
        tail: tail.to_string(),
    }
}

/// Rows for a timestamp input: local / UTC / ISO.
fn timestamp_rows(unix: i64, offset: i64, rel: &str) -> Vec<Row> {
    vec![
        row(format_local(unix, offset), "i18n:label.local", 100, rel),
        row(format_utc(unix), "i18n:label.utc", 90, rel),
        row(format_iso(unix, offset), "i18n:label.iso", 80, rel),
    ]
}

/// Rows for a datetime input (or "now" when `hint` is set): unix s/ms plus formats.
fn datetime_rows(unix: i64, millis: i64, offset: i64, rel: &str, hint: Option<&str>) -> Vec<Row> {
    let top = hint.unwrap_or(rel);
    vec![
        row(unix.to_string(), "i18n:label.unix", 100, top),
        row(millis.to_string(), "i18n:label.unix_ms", 90, top),
        row(format_local(unix, offset), "i18n:label.local", 80, rel),
        row(format_utc(unix), "i18n:label.utc", 70, rel),
        row(format_iso(unix, offset), "i18n:label.iso", 60, rel),
    ]
}

fn query_text(command: &str, search: &str) -> String {
    [command, search]
        .iter()
        .map(|p| p.trim())
        .filter(|p| !p.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
}

/// Outcome of handling a query, before translation.
#[derive(Debug, PartialEq, Eq)]
enum Outcome {
    Rows(Vec<Row>),
    Invalid,
}

/// Core query logic. `now_ms` is the current Unix time in milliseconds.
fn handle_text(text: &str, now_ms: i64, offset: i64, zh: bool, hint: &str) -> Outcome {
    let now = now_ms.div_euclid(1000);
    if text.is_empty() || text.eq_ignore_ascii_case("now") {
        let rel = relative_text(now, now, zh);
        return Outcome::Rows(datetime_rows(now, now_ms, offset, &rel, Some(hint)));
    }
    match parse_input(text, offset) {
        None => Outcome::Invalid,
        Some((unix, InputKind::Timestamp)) => {
            Outcome::Rows(timestamp_rows(unix, offset, &relative_text(now, unix, zh)))
        }
        Some((unix, InputKind::Datetime)) => Outcome::Rows(datetime_rows(
            unix,
            unix * 1000,
            offset,
            &relative_text(now, unix, zh),
            None,
        )),
    }
}

fn plugin_icon() -> WoxImage {
    WoxImage::relative_path("images/app.svg")
}

fn now_millis() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

/// Resolves an `i18n:` prefixed string through the host; plain strings pass through.
fn translate(ctx: &Context, api: &WoxApi, text: &str) -> String {
    match text.strip_prefix("i18n:") {
        Some(key) => {
            let v = api.get_translation(ctx, key);
            if v.is_empty() || v == key {
                text.to_string()
            } else {
                v
            }
        }
        None => text.to_string(),
    }
}

fn build_result(ctx: &Context, api: &WoxApi, r: Row) -> QueryResult {
    let value = r.value.clone();
    let action = api
        .action(ctx, "i18n:action.copy", move |act_ctx, act_api, _| {
            act_api.copy(act_ctx, CopyParams::text(&value));
        })
        .with_icon(WoxImage::svg(COPY_ICON_SVG))
        .with_default(true);
    let mut result = QueryResult::new(r.value)
        .with_subtitle(r.subtitle)
        .with_icon(plugin_icon())
        .with_score(r.score)
        .with_actions(vec![action]);
    if !r.tail.is_empty() {
        result = result.with_tails(vec![QueryResultTail::text(translate(ctx, api, &r.tail))]);
    }
    result
}

#[derive(Default)]
pub struct TimestampPlugin;

impl WoxPlugin for TimestampPlugin {
    fn init(&mut self, _ctx: &Context, _api: &WoxApi, _params: InitParams) -> PluginResult<()> {
        Ok(())
    }

    fn query(&mut self, ctx: &Context, api: &WoxApi, query: Query) -> PluginResult<QueryResponse> {
        // Wasm has no tz database: the offset comes from the setting, then TZ, else UTC.
        let setting = api.get_setting(ctx, "utc_offset");
        let offset = resolve_offset(&setting, std::env::var("TZ").ok().as_deref());
        let zh = api.get_translation(ctx, "lang.code") == "zh";
        let hint = translate(ctx, api, "i18n:hint.empty");
        let text = query_text(&query.command, &query.search);

        let results = match handle_text(&text, now_millis(), offset, zh, &hint) {
            Outcome::Rows(rows) => rows.into_iter().map(|r| build_result(ctx, api, r)).collect(),
            Outcome::Invalid => vec![QueryResult::new("i18n:hint.invalid")
                .with_subtitle("i18n:hint.invalid.subtitle")
                .with_icon(plugin_icon())
                .with_score(100)],
        };
        Ok(QueryResponse::from_results(results))
    }
}

export_wox_plugin!(TimestampPlugin);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn civil_round_trip() {
        assert_eq!(days_from_civil(1970, 1, 1), 0);
        assert_eq!(civil_from_days(days_from_civil(2024, 2, 29)), (2024, 2, 29));
        assert_eq!(civil_from_days(-1), (1969, 12, 31));
        assert_eq!(civil_to_secs(2009, 5, 1, 14, 57, 32), Some(1_241_189_852));
        assert_eq!(civil_to_secs(2023, 2, 29, 0, 0, 0), None);
    }

    #[test]
    fn formats_with_offset() {
        let unix = 1_241_189_852;
        assert_eq!(format_utc(unix), "2009-05-01 14:57:32");
        assert_eq!(format_local(unix, 8 * 3600), "2009-05-01 22:57:32");
        assert_eq!(format_iso(unix, 8 * 3600), "2009-05-01T22:57:32+08:00");
        assert_eq!(format_iso(unix, -(5 * 3600 + 1800)), "2009-05-01T09:27:32-05:30");
        assert_eq!(format_iso(unix, 0), "2009-05-01T14:57:32+00:00");
        assert_eq!(format_utc(-1), "1969-12-31 23:59:59");
    }

    #[test]
    fn parses_offsets() {
        assert_eq!(parse_offset("+08:00"), Some(28_800));
        assert_eq!(parse_offset("-5"), Some(-18_000));
        assert_eq!(parse_offset("UTC+8"), Some(28_800));
        assert_eq!(parse_offset("GMT-03:30"), Some(-12_600));
        assert_eq!(parse_offset("+0530"), Some(19_800));
        assert_eq!(parse_offset(""), None);
        assert_eq!(parse_offset("Asia/Shanghai"), None);
        assert_eq!(resolve_offset("", Some("UTC+9")), 32_400);
        assert_eq!(resolve_offset("+1", Some("UTC+9")), 3600);
        assert_eq!(resolve_offset("", None), 0);
    }

    #[test]
    fn timestamp_units() {
        assert_eq!(parse_timestamp("1241189852"), Some(1_241_189_852));
        assert_eq!(parse_timestamp("1241189852123"), Some(1_241_189_852));
        assert_eq!(parse_timestamp("1241189852123456"), Some(1_241_189_852));
        assert_eq!(parse_timestamp("1241189852123456789"), Some(1_241_189_852));
        assert_eq!(parse_timestamp("1241189852.5"), Some(1_241_189_852));
        assert_eq!(parse_timestamp("-1"), Some(-1));
        assert_eq!(parse_timestamp("abc"), None);
        assert_eq!(parse_timestamp("10000000000000000000000000"), None);
    }

    #[test]
    fn parses_datetime_formats() {
        let want = Some((1_241_189_852, InputKind::Datetime));
        for s in [
            "2009-05-01 14:57:32",
            "2009/05/01 14:57:32",
            "2009.05.01 14:57:32",
            "2009-05-01-14-57-32",
            "2009-05-01T14:57:32",
            "2009-05-01T14:57:32Z",
            "2009-05-01 22:57:32+08:00",
            "2009年5月1日 14:57:32",
            "2009-05-01 14：57：32",
        ] {
            assert_eq!(parse_input(s, 0), want, "{s}");
        }
        assert_eq!(parse_input("2009-05-01", 0).unwrap().0, 1_241_136_000);
        assert_eq!(parse_input("2009-05-01 14:57", 0).unwrap().0, 1_241_189_820);
        assert_eq!(parse_input("2009-05-01 14:57:32.123", 0).unwrap().0, 1_241_189_852);
        assert_eq!(parse_input("2009年05月01日", 0).unwrap().0, 1_241_136_000);
        assert_eq!(parse_input("2009-5-1 1:2:3", 0).unwrap().0, 1_241_139_723);
        assert_eq!(parse_input("1,241,189,852", 0), Some((1_241_189_852, InputKind::Timestamp)));
    }

    #[test]
    fn naive_datetime_uses_local_offset() {
        let (unix, _) = parse_input("2009-05-01 22:57:32", 8 * 3600).unwrap();
        assert_eq!(unix, 1_241_189_852);
        // Explicit offsets win over the local one.
        let (unix, _) = parse_input("2009-05-01T22:57:32+08:00", -3600).unwrap();
        assert_eq!(unix, 1_241_189_852);
    }

    #[test]
    fn rejects_invalid() {
        for s in ["hello", "2009-13-01", "2009-02-30", "2009-05-01 25:00:00", "2009-05-01 xx"] {
            assert_eq!(parse_input(s, 0), None, "{s}");
        }
    }

    #[test]
    fn relative_text_en_zh() {
        let now = 1_000_000;
        assert_eq!(relative_text(now, now - 2, false), "just now");
        assert_eq!(relative_text(now, now - 1, true), "刚刚");
        assert_eq!(relative_text(now, now - 30, false), "30 seconds ago");
        assert_eq!(relative_text(now, now - 60, false), "1 minute ago");
        assert_eq!(relative_text(now, now + 7200, false), "in 2 hours");
        assert_eq!(relative_text(now, now - 86_400 * 3, false), "3 days ago");
        assert_eq!(relative_text(now, now - 120, true), "2 分钟前");
        assert_eq!(relative_text(now, now + 86_400, true), "1 天后");
    }

    #[test]
    fn query_handling() {
        assert_eq!(query_text(" now ", ""), "now");
        assert_eq!(query_text("", "a b"), "a b");
        assert_eq!(query_text("2009-05-01", "14:57:32"), "2009-05-01 14:57:32");

        let now_ms = 1_241_189_852_500;
        let Outcome::Rows(rows) = handle_text("NOW", now_ms, 0, false, "hint") else {
            panic!("expected rows")
        };
        assert_eq!(rows.len(), 5);
        assert_eq!(rows[0].value, "1241189852");
        assert_eq!(rows[1].value, "1241189852500");
        assert_eq!(rows[0].tail, "hint");
        assert_eq!(rows[2].tail, "just now");

        let Outcome::Rows(rows) = handle_text("1241189852", now_ms, 8 * 3600, false, "") else {
            panic!("expected rows")
        };
        assert_eq!(rows.len(), 3);
        assert_eq!(rows[0].value, "2009-05-01 22:57:32");
        assert_eq!(rows[1].value, "2009-05-01 14:57:32");

        let Outcome::Rows(rows) = handle_text("2009-05-01 14:57:32", now_ms, 0, false, "") else {
            panic!("expected rows")
        };
        assert_eq!(rows.len(), 5);
        assert_eq!(rows[1].value, "1241189852000");

        assert_eq!(handle_text("garbage", now_ms, 0, false, ""), Outcome::Invalid);
    }
}
