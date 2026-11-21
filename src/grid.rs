//! Parsing the "Recent Appointments" grid on the staff home page.

use anyhow::{Context, Result};
use scraper::{ElementRef, Html, Selector};
use serde_json::Value;

#[derive(Debug, Clone)]
pub struct Appointment {
    pub student_id: String,
    pub student_name: String,
    pub calendar_instance_id: String,
    pub kiosk_visit_id: Option<String>,
    pub care_unit_id: Option<String>,
    /// e.g. "11/19/2026 7:28pm - 7:52pm ET (24m)"
    pub when: String,
    pub course: String,
    /// e.g. "Math Tutoring/Computer Science".
    pub service: String,
    pub report_filed: bool,
    /// Id of the filed summary report, if there is one (the "Report Details" link).
    pub evaluation_id: Option<String>,
    /// Minutes the displayed times were corrected by (the daylight-saving fix); 0 if untouched.
    pub time_shift: i32,
}

impl Appointment {
    /// Stable identity across reloads and re-sorting (drop-ins have a unique kiosk visit id).
    pub fn key(&self) -> String {
        match &self.kiosk_visit_id {
            Some(k) => format!("kiosk:{k}"),
            None => format!(
                "appt:{}:{}:{}",
                self.student_id, self.calendar_instance_id, self.when
            ),
        }
    }

    /// Shift the start/end times shown in the Date column by `minutes` (see `dst`).
    /// Leaves the row alone if it can't be parsed or would cross midnight.
    pub fn shift_times(&mut self, minutes: i32) {
        let Some((date, start, end)) = self.times() else {
            return;
        };
        let (Some(s), Some(e)) = (
            crate::form::shift_time(&start, minutes),
            crate::form::shift_time(&end, minutes),
        ) else {
            return;
        };
        let rest = self
            .when
            .splitn(5, ' ')
            .nth(4)
            .map(|r| format!(" {r}"))
            .unwrap_or_default();
        self.when = format!("{date} {s} - {e}{rest}");
        self.time_shift += minutes;
    }

    /// (date, start, end) parsed from the Date column, e.g. ("11/19/2026", "7:28pm", "7:52pm").
    pub fn times(&self) -> Option<(String, String, String)> {
        let mut words = self.when.split_whitespace();
        let date = words.next()?;
        let start = words.next()?;
        (words.next()? == "-").then_some(())?;
        let end = words.next()?;
        Some((date.into(), start.to_lowercase(), end.to_lowercase()))
    }
}

pub struct Page {
    pub rows: Vec<Appointment>,
    /// From "Showing items 1-10 of 65".
    pub total: Option<usize>,
}

fn sel(s: &str) -> Selector {
    Selector::parse(s).expect("static selector")
}

fn text(el: Option<&ElementRef>) -> String {
    el.map(|e| e.text().collect::<Vec<_>>().join(" "))
        .unwrap_or_default()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

/// Render a JSON scalar as the plain string a form would send (no quotes, null -> None).
fn scalar(v: &Value) -> Option<String> {
    match v {
        Value::Null => None,
        Value::String(s) if s.is_empty() => None,
        Value::String(s) => Some(s.clone()),
        other => Some(other.to_string()),
    }
}

/// The report id from a "Report Details" link: `show_appointment_summary_report(14758417, ...)`.
fn report_link_id(td: Option<&ElementRef>) -> Option<String> {
    let link = td?
        .select(&sel("a[onclick]"))
        .next()?
        .value()
        .attr("onclick")?;
    let args = link.strip_prefix("show_appointment_summary_report(")?;
    let id: String = args.chars().take_while(|c| c.is_ascii_digit()).collect();
    (!id.is_empty()).then_some(id)
}

/// Parse one page of the grid. Columns are: checkbox, n/m, Date, Service, Course, Comment,
/// Attendee, Report Filed?, Details. A nonzero `evaluation_id` means a report already exists.
pub fn parse(html: &str) -> Result<Page> {
    let doc = Html::parse_fragment(html);
    let total = doc
        .select(&sel(".gz__pagination-header"))
        .next()
        .and_then(|el| text(Some(&el)).rsplit(' ').next()?.parse().ok());
    let row_sel = sel("table.gz_table tbody tr");
    let checkbox_sel = sel("td.gz_checkbox input[type=checkbox]");
    let td_sel = sel(":scope > td");

    let mut out = Vec::new();
    for row in doc.select(&row_sel) {
        let Some(cb) = row.select(&checkbox_sel).next() else {
            continue;
        };
        let raw = cb
            .value()
            .attr("value")
            .context("row checkbox has no value")?;
        let data: Value = serde_json::from_str(raw).context("row checkbox value is not JSON")?;
        let tds: Vec<ElementRef> = row.select(&td_sel).collect();
        out.push(Appointment {
            student_id: scalar(&data["student_id"]).context("row missing student_id")?,
            student_name: scalar(&data["label"]).unwrap_or_else(|| text(tds.get(6))),
            calendar_instance_id: scalar(&data["calendar_instance_id"]).unwrap_or_default(),
            kiosk_visit_id: scalar(&data["kiosk_visit_id"]),
            care_unit_id: scalar(&data["care_unit_id"]),
            when: text(tds.get(2)),
            course: text(tds.get(4)),
            service: text(tds.get(3)),
            report_filed: !text(tds.get(7)).to_lowercase().starts_with("not yet")
                || scalar(&data["evaluation_id"]).is_some_and(|id| id != "0"),
            evaluation_id: scalar(&data["evaluation_id"])
                .filter(|id| id != "0")
                .or_else(|| report_link_id(tds.get(7))),
            time_shift: 0,
        });
    }
    Ok(Page { rows: out, total })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn appt(when: &str) -> Appointment {
        Appointment {
            student_id: "1".into(),
            student_name: "x".into(),
            calendar_instance_id: "-2".into(),
            kiosk_visit_id: Some("1".into()),
            care_unit_id: None,
            when: when.into(),
            course: String::new(),
            report_filed: false,
            service: String::new(),
            evaluation_id: None,
            time_shift: 0,
        }
    }

    #[test]
    fn shifts_grid_times() {
        let mut a = appt("11/19/2026 7:28pm - 7:52pm ET (24m)");
        a.shift_times(60);
        assert_eq!(a.when, "11/19/2026 8:28pm - 8:52pm ET (24m)");
        assert_eq!(
            a.times(),
            Some(("11/19/2026".into(), "8:28pm".into(), "8:52pm".into()))
        );
        let mut late = appt("11/19/2026 11:30pm - 11:45pm ET (15m)");
        late.shift_times(60);
        assert_eq!(late.when, "11/19/2026 11:30pm - 11:45pm ET (15m)");
    }

    #[test]
    fn parses_grid_times() {
        let a = appt("11/19/2026 7:28pm - 7:52pm ET (24m)");
        assert_eq!(
            a.times(),
            Some(("11/19/2026".into(), "7:28pm".into(), "7:52pm".into()))
        );
        assert_eq!(appt("garbage").times(), None);
    }

    #[test]
    fn parses_report_id_and_service() {
        let html = r##"<table class='gz_table'><tbody><tr>
            <td class="gz_checkbox"><input type="checkbox" value='{"student_id":5,"label":"Omondi, Ephraim","calendar_instance_id":-2,"evaluation_id":0,"kiosk_visit_id":"12019634","care_unit_id":"51"}'></td>
            <td>1/1</td><td>11/19/2026 <br /> 7:28pm - 7:52pm ET <br> (24m)</td>
            <td>Math Tutoring/Computer Science</td><td>CSAS-1114 Intro to Program Design I</td><td></td>
            <td><a href="/users/5">Omondi, Ephraim</a></td>
            <td><a href="#" onclick="show_appointment_summary_report(14758417, 'recent_appointments', {});; return false;">Report Details</a></td>
        </tr></tbody></table>"##;
        let a = &parse(html).unwrap().rows[0];
        assert!(a.report_filed);
        assert_eq!(a.evaluation_id.as_deref(), Some("14758417"));
        assert_eq!(a.service, "Math Tutoring/Computer Science");
    }

    #[test]
    fn parses_pagination_total() {
        let html = "<table class='gz_table'><tbody></tbody></table>\
                    <label class='gz__pagination-header'>Showing items 1-10 of 65</label>";
        assert_eq!(parse(html).unwrap().total, Some(65));
    }
}
