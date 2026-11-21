//! The fetch → prepare → submit workflow, shared by the CLI and the TUI.

use crate::client::Eab;
use crate::form::{self, SummaryForm};
use crate::grid::{self, Appointment};
use anyhow::{Result, bail};

/// Fetch the Recent Appointments grid page by page, handing each page to `on_page` as it arrives.
/// Rows that still need a summary get the daylight-saving correction when it's enabled.
pub fn for_each_page(eab: &Eab, mut on_page: impl FnMut(grid::Page)) -> Result<()> {
    const MAX_PAGES: usize = 100;
    let mut seen = 0;
    for page in 1..=MAX_PAGES {
        let html = eab.get_html(
            "/gridzilla/homes/recent_appointments_grid",
            &[
                ("id", eab.config.user_id.clone()),
                ("page", page.to_string()),
            ],
        )?;
        let mut parsed = grid::parse(&html)?;
        if eab.config.dst_fix {
            let today = crate::dst::today();
            for a in parsed.rows.iter_mut().filter(|a| !a.report_filed) {
                if let Some((date, _, _)) = a.times() {
                    a.shift_times(crate::dst::correction(&date, today));
                }
            }
        }
        let (count, total) = (parsed.rows.len(), parsed.total);
        seen += count;
        on_page(parsed);
        if count == 0 || total.is_none_or(|t| seen >= t) {
            break;
        }
    }
    Ok(())
}

/// Fetch every page of the Recent Appointments grid.
pub fn recent(eab: &Eab, include_filed: bool) -> Result<Vec<Appointment>> {
    let mut appts = Vec::new();
    for_each_page(eab, |page| appts.extend(page.rows))?;
    if !include_filed {
        appts.retain(|a| !a.report_filed);
    }
    crate::display::sort(&mut appts);
    Ok(appts)
}

/// Load the summary form for an appointment, apply the same time correction as the grid, check
/// the date/time against the grid row, then pad zero-length sessions.
pub fn prepare(eab: &Eab, a: &Appointment) -> Result<SummaryForm> {
    let Some(kiosk_visit_id) = &a.kiosk_visit_id else {
        bail!(
            "{} on {} is a scheduled appointment, not a drop-in visit; only drop-ins are supported so far. \
             File it in the browser (ideally while capturing a HAR so support can be added).",
            a.student_name,
            a.when
        );
    };
    let query = vec![
        ("summary_report_type", "appointment".to_string()),
        ("is_no_show", "false".into()),
        ("student_ids[]", a.student_id.clone()),
        ("calendar_instance_id", a.calendar_instance_id.clone()),
        ("grid_names", "recent_appointments".into()),
        ("target_user_id", eab.config.user_id.clone()),
        ("kiosk_visit_id", kiosk_visit_id.clone()),
        ("care_unit_id", a.care_unit_id.clone().unwrap_or_default()),
    ];
    let html = eab.get_html(
        &format!("/users/{}/evaluations/summary_report", a.student_id),
        &query,
    )?;
    let mut form = form::parse(&html)?;
    if eab.config.dst_fix {
        form.shift_times(crate::dst::correction(&form.date, crate::dst::today()))?;
    }

    let from_form = (form.date.clone(), form.start.clone(), form.end.clone());
    match a.times() {
        Some(from_grid) if from_grid == from_form => {
            form.ensure_nonzero_length();
            Ok(form)
        }
        other => bail!(
            "date/time mismatch, not submitting: grid says {:?} ({}), form says {from_form:?}",
            other,
            a.when
        ),
    }
}

/// Submit the summary. Returns the server's confirmation message.
pub fn submit(eab: &Eab, form: &SummaryForm, message: &str) -> Result<String> {
    if message.trim().is_empty() {
        bail!("summary is empty");
    }
    let resp = eab.post_multipart(&form.action, &form.csrf_token, &form.submission(message))?;
    if !(resp["success"] == "true" || resp["success"] == true) {
        bail!("server did not accept the summary: {resp}");
    }
    Ok(resp["messages"].as_str().unwrap_or("ok").to_string())
}
