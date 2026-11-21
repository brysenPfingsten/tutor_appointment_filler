mod client;
mod display;
mod dst;
mod firefox;
mod form;
mod grid;
mod summary;
mod tui;
mod worker;

use anyhow::{Context, Result};
use clap::{Parser, Subcommand};
use client::{Config, Eab};
use std::io::Write;

/// Fill in EAB Navigate appointment summaries. Run with no subcommand for the interactive TUI.
#[derive(Parser)]
#[command(name = "tas")]
struct Cli {
    #[command(subcommand)]
    cmd: Option<Cmd>,
}

#[derive(Subcommand)]
enum Cmd {
    /// Interactive TUI (the default): pick an appointment, type a summary, Enter to submit.
    Tui,
    /// List recent appointments still missing a summary.
    List {
        /// Include appointments that already have a summary filed.
        #[arg(long)]
        all: bool,
    },
    /// File a summary for appointment N (as numbered by `list`). Shows a preview and asks first.
    Fill {
        n: usize,
        /// The summary text. Separate paragraphs with a blank line.
        #[arg(short, long)]
        message: String,
        /// Submit without asking for confirmation.
        #[arg(short, long)]
        yes: bool,
    },
    /// Debug: parse a saved summary-form HTML file and print the fields that would be sent.
    ParseForm {
        path: String,
        #[arg(short, long, default_value = "(summary)")]
        message: String,
    },
    /// Debug: parse a saved appointments-grid HTML file and print every row.
    ParseGrid { path: String },
}

fn main() -> Result<()> {
    match Cli::parse().cmd.unwrap_or(Cmd::Tui) {
        Cmd::Tui => tui::run(Eab::new(Config::load()?)?)?,
        Cmd::List { all } => {
            let eab = Eab::new(Config::load()?)?;
            let appts = summary::recent(&eab, all)?;
            if appts.is_empty() {
                println!("Nothing to fill in.");
            }
            print_appointments(&appts);
        }
        Cmd::Fill { n, message, yes } => {
            let eab = Eab::new(Config::load()?)?;
            let appts = summary::recent(&eab, false)?;
            let appt = n
                .checked_sub(1)
                .and_then(|i| appts.get(i))
                .with_context(|| {
                    format!("no appointment #{n}; run `list` to see what's pending")
                })?;
            let form = summary::prepare(&eab, appt)?;

            println!("Student:  {}", display::name(&appt.student_name));
            println!("Course:   {}", display::course(&appt.course));
            let note = if form.end_extended {
                "  (start = end, so 15m added)"
            } else {
                ""
            };
            println!(
                "When:     {} {} - {}{note}",
                form.date, form.start, form.end
            );
            if form.time_shift != 0 {
                println!(
                    "          (corrected {:+}m for EAB's daylight-saving bug)",
                    form.time_shift
                );
            }
            println!("Location: {}", form.value("evaluation[location]"));
            println!("Type:     In-Person");
            println!("Summary:  {message}");

            if !yes && !confirm("Submit this summary?")? {
                println!("Not submitted.");
                return Ok(());
            }
            println!("Submitted: {}", summary::submit(&eab, &form, &message)?);
        }
        Cmd::ParseForm { path, message } => {
            let form = form::parse(&std::fs::read_to_string(&path)?)?;
            print_fields(&form.submission(&message));
        }
        Cmd::ParseGrid { path } => {
            let mut page = grid::parse(&std::fs::read_to_string(&path)?)?;
            display::sort(&mut page.rows);
            print_appointments(&page.rows);
            println!("(total reported by grid: {:?})", page.total);
        }
    }
    Ok(())
}

fn print_appointments(appts: &[grid::Appointment]) {
    for (i, a) in appts.iter().enumerate() {
        let mark = if a.report_filed { "filed" } else { "TODO " };
        let (date, time) = display::when(a);
        let (name, course) = (display::name(&a.student_name), display::course(&a.course));
        println!(
            "{:>3}. [{mark}] {date:<6} {time:<21} {name:<26} {course}",
            i + 1
        );
    }
}

fn print_fields(fields: &[(String, String)]) {
    for (k, v) in fields {
        let v = if k == "authenticity_token" {
            "<redacted>"
        } else {
            v
        };
        println!("{k} = {v}");
    }
}

fn confirm(prompt: &str) -> Result<bool> {
    print!("{prompt} [y/N] ");
    std::io::stdout().flush()?;
    let mut line = String::new();
    std::io::stdin().read_line(&mut line)?;
    Ok(matches!(line.trim(), "y" | "Y" | "yes"))
}
