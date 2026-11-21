//! Compact, human-friendly formatting of grid values. Anything that doesn't parse is shown as-is.

use crate::grid::Appointment;
use std::cmp::Reverse;

/// "Last, First" or "Last, First M" -> "First Last" / "First M Last".
pub fn name(raw: &str) -> String {
    let parse = || {
        let (last, rest) = raw.split_once(", ")?;
        let mut words = rest.split_whitespace();
        let first = words.next()?;
        let middle = words.next();
        if words.next().is_some() || last.contains(',') || last.trim().is_empty() {
            return None;
        }
        let ok_word = |w: &str| w.chars().all(|c| c.is_alphabetic() || "-'.".contains(c));
        if !ok_word(first) || !last.split_whitespace().all(ok_word) {
            return None;
        }
        Some(match middle {
            None => format!("{first} {last}"),
            Some(m) => {
                let mut chars = m.trim_end_matches('.').chars();
                let initial = chars
                    .next()
                    .filter(|c| c.is_alphabetic() && chars.next().is_none())?;
                format!("{first} {} {last}", initial.to_uppercase())
            }
        })
    };
    parse().unwrap_or_else(|| raw.to_string())
}

/// "11/19/2026" -> "Nov 19"; "01/05/2027" -> "Jan 05". (Sorting still uses the full date.)
pub fn date(raw: &str) -> Option<String> {
    let (m, d, _) = mdy(raw)?;
    const MONTHS: [&str; 12] = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ];
    Some(format!("{} {d:02}", MONTHS[(m - 1) as usize]))
}

fn mdy(raw: &str) -> Option<(u32, u32, u32)> {
    let mut parts = raw.split('/').map(|p| p.parse::<u32>().ok());
    let (m, d, y) = (parts.next()??, parts.next()??, parts.next()??);
    ((1..=12).contains(&m) && (1..=31).contains(&d) && parts.next().is_none()).then_some((m, d, y))
}

/// "7:28pm" -> minutes since midnight, plus 'a'/'p'.
fn time(raw: &str) -> Option<(u32, char)> {
    let raw = raw.trim().to_lowercase();
    let (hm, suffix) = if let Some(hm) = raw.strip_suffix("am") {
        (hm, 'a')
    } else {
        (raw.strip_suffix("pm")?, 'p')
    };
    let (h, m) = hm.trim().split_once(':')?;
    let (h, m): (u32, u32) = (h.parse().ok()?, m.parse().ok()?);
    if !(1..=12).contains(&h) || m > 59 {
        return None;
    }
    let h24 = (h % 12) + if suffix == 'p' { 12 } else { 0 };
    Some((h24 * 60 + m, suffix))
}

/// ("5:00pm", "6:34pm") -> "5:00-6:34p (94m)"; ("11:30am", "12:15pm") -> "11:30a-12:15p (45m)".
/// Pass `minutes` when the duration is known: EAB counts seconds, so its minutes can differ by one.
pub fn time_range(start: &str, end: &str, minutes: Option<u32>) -> Option<String> {
    let ((s, s_suffix), (e, e_suffix)) = (time(start)?, time(end)?);
    let strip = |t: &str| {
        t.trim()
            .to_lowercase()
            .trim_end_matches(['a', 'm', 'p'])
            .to_string()
    };
    let minutes = minutes.unwrap_or((e + 24 * 60 - s) % (24 * 60));
    let range = if s_suffix == e_suffix {
        format!("{}-{}{e_suffix}", strip(start), strip(end))
    } else {
        format!("{}{s_suffix}-{}{e_suffix}", strip(start), strip(end))
    };
    Some(format!("{range} ({minutes}m)"))
}

/// Display date and time for an appointment, falling back to the grid's raw text.
pub fn when(a: &Appointment) -> (String, String) {
    let minutes = a
        .when
        .rsplit_once('(')
        .and_then(|(_, m)| m.strip_suffix("m)")?.parse().ok());
    a.times()
        .and_then(|(d, s, e)| Some((date(&d)?, time_range(&s, &e, minutes)?)))
        .unwrap_or_else(|| (a.when.clone(), String::new()))
}

/// "CSAS-1114 Intro to Program Design I" -> "Intro I"; "CSAS-2123 Intro Object-Orient Design I" -> "Objects".
pub fn course(raw: &str) -> String {
    let title = match raw.split_once(' ') {
        Some((code, rest)) if code.contains('-') && code.chars().any(|c| c.is_ascii_digit()) => {
            rest
        }
        _ => raw,
    };
    let lower = title.to_lowercase();
    if let Some(level) = lower.strip_prefix("intro to program design ")
        && !level.is_empty()
        && level.chars().all(|c| c == 'i')
    {
        return format!("Intro {}", level.to_uppercase());
    }
    if lower.contains("object") && lower.contains("orient") {
        return "Objects".into();
    }
    raw.to_string()
}

/// Sort to-do appointments first, then filed ones; each group most recent first.
pub fn sort(appts: &mut [Appointment]) {
    appts.sort_by_key(|a| {
        let key = a.times().and_then(|(d, s, _)| {
            let (m, day, y) = mdy(&d)?;
            Some((y, m, day, time(&s)?.0))
        });
        (a.report_filed, Reverse(key))
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names() {
        assert_eq!(name("Omondi, Ephraim"), "Ephraim Omondi");
        assert_eq!(name("Smith, John q"), "John Q Smith");
        assert_eq!(name("Smith, John Q."), "John Q Smith");
        assert_eq!(name("O'Neil-Ruiz, Ana"), "Ana O'Neil-Ruiz");
        assert_eq!(
            name("Conteh, Michael j (Michael)"),
            "Conteh, Michael j (Michael)"
        );
        assert_eq!(name("Smith, Mary Ann"), "Smith, Mary Ann");
        assert_eq!(name("Cher"), "Cher");
    }

    #[test]
    fn dates() {
        assert_eq!(date("11/19/2026").as_deref(), Some("Nov 19"));
        assert_eq!(date("01/05/2027").as_deref(), Some("Jan 05"));
        assert_eq!(date("13/05/2027"), None);
    }

    #[test]
    fn times() {
        assert_eq!(
            time_range("5:00pm", "6:34pm", None).as_deref(),
            Some("5:00-6:34p (94m)")
        );
        assert_eq!(
            time_range("7:28pm", "7:52pm", None).as_deref(),
            Some("7:28-7:52p (24m)")
        );
        assert_eq!(
            time_range("11:30am", "12:15pm", None).as_deref(),
            Some("11:30a-12:15p (45m)")
        );
        assert_eq!(
            time_range("12:05pm", "1:00pm", None).as_deref(),
            Some("12:05-1:00p (55m)")
        );
        assert_eq!(
            time_range("5:07pm", "5:07pm", None).as_deref(),
            Some("5:07-5:07p (0m)")
        );
        assert_eq!(time_range("later", "5:07pm", None), None);
    }

    #[test]
    fn courses() {
        assert_eq!(course("CSAS-1114 Intro to Program Design I"), "Intro I");
        assert_eq!(course("CSAS-1115 Intro to Program Design II"), "Intro II");
        assert_eq!(course("CSAS-2123 Intro Object-Orient Design I"), "Objects");
        assert_eq!(
            course("MATH-1501 Calculus I - Math - Phys Sci"),
            "MATH-1501 Calculus I - Math - Phys Sci"
        );
    }

    fn appt(when: &str, filed: bool) -> Appointment {
        Appointment {
            student_id: "1".into(),
            student_name: when.into(),
            calendar_instance_id: "-2".into(),
            kiosk_visit_id: None,
            care_unit_id: None,
            when: when.into(),
            course: String::new(),
            report_filed: filed,
            service: String::new(),
            evaluation_id: None,
            time_shift: 0,
        }
    }

    #[test]
    fn sorts_todo_first_then_most_recent() {
        let mut v = vec![
            appt("11/09/2026 5:01pm - 6:41pm ET (100m)", false),
            appt("11/19/2026 7:28pm - 7:52pm ET (24m)", true),
            appt("11/19/2026 5:05pm - 5:36pm ET (31m)", false),
            appt("12/01/2025 9:00am - 9:30am ET (30m)", false),
            appt("11/10/2026 5:00pm - 7:28pm ET (147m)", true),
        ];
        sort(&mut v);
        let order: Vec<_> = v.iter().map(|a| &a.when[..10]).collect();
        assert_eq!(
            order,
            [
                "11/19/2026",
                "11/09/2026",
                "12/01/2025",
                "11/19/2026",
                "11/10/2026"
            ]
        );
    }

    #[test]
    fn when_prefers_grid_duration() {
        let a = appt("11/10/2026 5:00pm - 7:28pm ET (147m)", false);
        assert_eq!(when(&a), ("Nov 10".into(), "5:00-7:28p (147m)".into()));
        let b = appt("unparseable", false);
        assert_eq!(when(&b), ("unparseable".into(), String::new()));
    }
}
