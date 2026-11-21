//! Turning the server-rendered summary report form into the multipart fields the browser submits.

use anyhow::{Context, Result, bail};
use scraper::{ElementRef, Html, Selector};
use serde_json::Value;

#[derive(Clone)]
pub struct SummaryForm {
    /// Form action path, e.g. `/users/123/evaluations/create_from_visit.json`.
    pub action: String,
    pub csrf_token: String,
    /// Fields in document order. Order matters: Rails groups `attendance[][...]` by position.
    pub fields: Vec<(String, String)>,
    /// Appointment date (MM/DD/YYYY) and times as the server recorded them at check-in/out.
    pub date: String,
    pub start: String,
    pub end: String,
    pub in_person_id: String,
    /// True if `end` was pushed later by `ensure_nonzero_length`.
    pub end_extended: bool,
    /// Minutes all times were corrected by (the daylight-saving fix); 0 if untouched.
    pub time_shift: i32,
}

fn sel(s: &str) -> Selector {
    Selector::parse(s).expect("static selector")
}

/// Serialize the form the way the page's JavaScript does: native inputs in document order, then
/// combobox values, with `evaluation[course_id][]` sent as `evaluation[course_id]`.
pub fn parse(html: &str) -> Result<SummaryForm> {
    let doc = Html::parse_fragment(html);
    let form = doc
        .select(&sel("form#new_evaluation"))
        .next()
        .context("summary report form not found in page")?;
    let action = form
        .value()
        .attr("action")
        .context("form has no action")?
        .to_string();

    let mut fields = Vec::new();
    let mut combo_fields = Vec::new();
    for el in form.select(&sel("input, textarea, hi-combobox")) {
        let Some(name) = el.value().attr("name") else {
            continue;
        };
        match el.value().name() {
            "input" => {
                let ty = el.value().attr("type").unwrap_or("text");
                match ty {
                    "submit" | "button" | "reset" | "image" => continue,
                    "checkbox" | "radio" if el.value().attr("checked").is_none() => continue,
                    _ => {}
                }
                let value = if ty == "file" {
                    ""
                } else {
                    el.value().attr("value").unwrap_or("")
                };
                fields.push((name.to_string(), value.to_string()));
            }
            "textarea" => fields.push((
                name.to_string(),
                el.text().collect::<String>().trim().to_string(),
            )),
            _ => {
                let name = if name == "evaluation[course_id][]" {
                    "evaluation[course_id]"
                } else {
                    name
                };
                for v in combobox_values(&el)? {
                    combo_fields.push((name.to_string(), v));
                }
            }
        }
    }
    fields.extend(combo_fields);

    let csrf_token = field(&fields, "authenticity_token")
        .context("form has no authenticity_token")?
        .to_string();

    let check_in = form
        .select(&sel("input.attendance_checked_in_time"))
        .next()
        .context("no student check-in time on form")?;
    let date = check_in
        .value()
        .attr("data-date")
        .context("check-in has no data-date")?
        .to_string();
    let start = normalize_time(check_in.value().attr("value").unwrap_or(""))?;
    let end = form
        .select(&sel("input.attendance_checked_out_time"))
        .next()
        .and_then(|e| e.value().attr("value"))
        .context("no student check-out time on form")?;
    let end = normalize_time(end)?;

    let in_person_id = meeting_type_id(&form, "in-person")?;

    Ok(SummaryForm {
        action,
        csrf_token,
        fields,
        date,
        start,
        end,
        in_person_id,
        end_extended: false,
        time_shift: 0,
    })
}

fn combobox_values(el: &ElementRef) -> Result<Vec<String>> {
    if let Some(values) = el.value().attr("values") {
        let arr: Vec<Value> =
            serde_json::from_str(values).context("combobox values is not JSON")?;
        return Ok(arr
            .iter()
            .map(|v| match v {
                Value::String(s) => s.clone(),
                other => other.to_string(),
            })
            .collect());
    }
    let v = el
        .value()
        .attr("value")
        .or(el.value().attr("data-val"))
        .unwrap_or("");
    Ok(if v.is_empty() {
        vec![]
    } else {
        vec![v.to_string()]
    })
}

fn meeting_type_id(form: &ElementRef, wanted: &str) -> Result<String> {
    let combo = form
        .select(&sel(
            r#"hi-combobox[name="evaluation[meeting_type_ids][]"]"#,
        ))
        .next()
        .context("no meeting type selector on form")?;
    let options: Vec<Value> = serde_json::from_str(combo.value().attr("input").unwrap_or("[]"))?;
    let norm = |s: &str| s.to_lowercase().replace([' ', '-'], "");
    options
        .iter()
        .find(|o| o["title"].as_str().is_some_and(|t| norm(t) == norm(wanted)))
        .map(|o| o["value"].to_string().trim_matches('"').to_string())
        .with_context(|| format!("meeting type {wanted:?} not offered"))
}

fn field<'a>(fields: &'a [(String, String)], name: &str) -> Option<&'a str> {
    fields
        .iter()
        .find(|(k, _)| k == name)
        .map(|(_, v)| v.as_str())
}

/// "07:28 PM" -> "7:28pm" (the format the browser submits).
fn normalize_time(t: &str) -> Result<String> {
    let t = t.trim().to_lowercase().replace(' ', "");
    let Some((h, rest)) = t.split_once(':') else {
        bail!("unrecognized time {t:?}")
    };
    let h: u32 = h
        .parse()
        .with_context(|| format!("unrecognized time {t:?}"))?;
    Ok(format!("{h}:{rest}"))
}

fn escape_html(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

/// "h:mmam"/"h:mmpm" <-> minutes since midnight.
fn to_minutes(t: &str) -> Option<u32> {
    let t = normalize_time(t).ok()?;
    let (hm, pm) = match t.strip_suffix("pm") {
        Some(hm) => (hm, true),
        None => (t.strip_suffix("am")?, false),
    };
    let (h, m) = hm.split_once(':')?;
    let (h, m): (u32, u32) = (h.parse().ok()?, m.parse().ok()?);
    ((1..=12).contains(&h) && m < 60).then(|| ((h % 12) + if pm { 12 } else { 0 }) * 60 + m)
}

fn from_minutes(total: u32) -> String {
    let (h24, m) = (total / 60, total % 60);
    let h12 = if h24 % 12 == 0 { 12 } else { h24 % 12 };
    format!("{h12}:{m:02}{}", if h24 < 12 { "am" } else { "pm" })
}

/// Shift a time like "7:28pm" by `minutes`. None if it would cross midnight (the date would change).
pub fn shift_time(t: &str, minutes: i32) -> Option<String> {
    let shifted = to_minutes(t)? as i32 + minutes;
    (0..24 * 60)
        .contains(&shifted)
        .then(|| from_minutes(shifted as u32))
}

impl SummaryForm {
    /// Apply the configured correction to every time that gets submitted.
    pub fn shift_times(&mut self, minutes: i32) -> Result<()> {
        if minutes == 0 {
            return Ok(());
        }
        let shift = |t: &str| {
            shift_time(t, minutes).with_context(|| {
                format!("shifting {t} by {minutes}m would cross midnight; file this one by hand")
            })
        };
        self.start = shift(&self.start)?;
        self.end = shift(&self.end)?;
        for (k, v) in &mut self.fields {
            if k == "attendance[][student_checked_in_time]"
                || k == "attendance[][student_checked_out_time]"
            {
                *v = shift(v)?;
            }
        }
        self.time_shift += minutes;
        Ok(())
    }

    /// EAB won't accept a session whose end equals its start (e.g. a check-out at the same minute),
    /// so push the end 15 minutes later, capped at 11:59pm because the form allows nothing later.
    pub fn ensure_nonzero_length(&mut self) {
        const EXTRA: u32 = 15;
        const LAST: u32 = 23 * 60 + 59;
        let (Some(start), Some(end)) = (to_minutes(&self.start), to_minutes(&self.end)) else {
            return;
        };
        if start != end || end >= LAST {
            return;
        }
        let new_end = from_minutes((end + EXTRA).min(LAST));
        for (k, v) in &mut self.fields {
            if k == "attendance[][student_checked_out_time]" && to_minutes(v) == Some(end) {
                *v = new_end.clone();
            }
        }
        self.end = new_end;
        self.end_extended = true;
    }

    /// The form's prefilled value for a field, e.g. `evaluation[location]`.
    pub fn value(&self, name: &str) -> &str {
        field(&self.fields, name).unwrap_or("")
    }

    /// The fields to submit: the form's defaults with the real date/time, In-Person, and the summary.
    pub fn submission(&self, summary: &str) -> Vec<(String, String)> {
        let comment: String = summary
            .split("\n\n")
            .map(str::trim)
            .filter(|p| !p.is_empty())
            .map(|p| format!("<p>{}</p>", escape_html(p).replace('\n', "<br>")))
            .collect();

        let mut out: Vec<(String, String)> = self
            .fields
            .iter()
            .filter(|(k, _)| k != "evaluation[meeting_type_ids][]")
            .map(|(k, v)| {
                let v = match k.as_str() {
                    "attendance_date" => self.date.clone(),
                    "evaluation[interaction_start_time]" => self.start.clone(),
                    "evaluation[interaction_end_time]" => self.end.clone(),
                    "attendance[][student_checked_in_time]"
                    | "attendance[][student_checked_out_time]" => {
                        normalize_time(v).unwrap_or_else(|_| v.clone())
                    }
                    "evaluation[comment]" => comment.clone(),
                    _ => v.clone(),
                };
                (k.clone(), v)
            })
            .collect();
        out.push((
            "evaluation[meeting_type_ids][]".into(),
            self.in_person_id.clone(),
        ));
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn form(start: &str, end: &str) -> SummaryForm {
        SummaryForm {
            action: "/x".into(),
            csrf_token: "t".into(),
            fields: vec![
                ("attendance_date".into(), "11/21/2026".into()),
                ("evaluation[interaction_start_time]".into(), "now".into()),
                ("evaluation[interaction_end_time]".into(), "".into()),
                (
                    "attendance[][student_checked_in_time]".into(),
                    start.to_uppercase(),
                ),
                (
                    "attendance[][student_checked_out_time]".into(),
                    end.to_uppercase(),
                ),
            ],
            date: "11/10/2026".into(),
            start: normalize_time(start).unwrap(),
            end: normalize_time(end).unwrap(),
            in_person_id: "366".into(),
            end_extended: false,
            time_shift: 0,
        }
    }

    fn sent<'a>(fields: &'a [(String, String)], name: &str) -> &'a str {
        fields
            .iter()
            .find(|(k, _)| k == name)
            .map(|(_, v)| v.as_str())
            .unwrap()
    }

    #[test]
    fn shifts_all_submitted_times() {
        let mut f = form("07:28 PM", "07:52 PM");
        f.shift_times(60).unwrap();
        let fields = f.submission("x");
        assert_eq!(
            sent(&fields, "evaluation[interaction_start_time]"),
            "8:28pm"
        );
        assert_eq!(sent(&fields, "evaluation[interaction_end_time]"), "8:52pm");
        assert_eq!(
            sent(&fields, "attendance[][student_checked_in_time]"),
            "8:28pm"
        );
        assert_eq!(
            sent(&fields, "attendance[][student_checked_out_time]"),
            "8:52pm"
        );
        assert_eq!(sent(&fields, "attendance_date"), "11/10/2026");

        let mut f = form("11:30 AM", "11:45 AM");
        f.shift_times(60).unwrap();
        assert_eq!((f.start.as_str(), f.end.as_str()), ("12:30pm", "12:45pm"));

        assert!(form("11:30 PM", "11:45 PM").shift_times(60).is_err());
        let mut f = form("07:28 PM", "07:52 PM");
        f.shift_times(0).unwrap();
        assert_eq!(f.start, "7:28pm");
    }

    #[test]
    fn zero_length_session_gets_15_minutes() {
        let mut f = form("05:07 PM", "05:07 PM");
        f.ensure_nonzero_length();
        assert!(f.end_extended);
        assert_eq!(f.end, "5:22pm");
        let fields = f.submission("x");
        assert_eq!(
            sent(&fields, "evaluation[interaction_start_time]"),
            "5:07pm"
        );
        assert_eq!(sent(&fields, "evaluation[interaction_end_time]"), "5:22pm");
        assert_eq!(
            sent(&fields, "attendance[][student_checked_in_time]"),
            "5:07pm"
        );
        assert_eq!(
            sent(&fields, "attendance[][student_checked_out_time]"),
            "5:22pm"
        );
    }

    #[test]
    fn zero_length_edge_cases() {
        let mut f = form("11:55 AM", "11:55 AM");
        f.ensure_nonzero_length();
        assert_eq!(f.end, "12:10pm");

        let mut f = form("11:50 PM", "11:50 PM");
        f.ensure_nonzero_length();
        assert_eq!(f.end, "11:59pm");

        let mut f = form("05:07 PM", "05:36 PM");
        f.ensure_nonzero_length();
        assert!(!f.end_extended);
        assert_eq!(f.end, "5:36pm");
    }

    #[test]
    fn normalizes_times() {
        assert_eq!(normalize_time("07:28 PM").unwrap(), "7:28pm");
        assert_eq!(normalize_time("12:05 AM").unwrap(), "12:05am");
        assert_eq!(normalize_time("7:52pm").unwrap(), "7:52pm");
    }
}
