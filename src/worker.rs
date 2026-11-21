//! Background thread for the TUI's network calls.
//!
//! Jobs run one at a time in the order they were queued, so a reload queued after a submit
//! always sees that submit's result.

use crate::client::Eab;
use crate::form::SummaryForm;
use crate::grid::Appointment;
use crate::summary;
use anyhow::Result;
use std::sync::mpsc::{self, Receiver, Sender};

pub enum Job {
    /// Fetch every page of the appointments grid.
    Load,
    /// Fetch an appointment's summary form (to show its details while the summary is being typed).
    Prepare { key: String, appt: Appointment },
    /// Submit a summary. With no `form`, it is fetched first (with the usual date/time cross-check).
    Submit {
        key: String,
        appt: Appointment,
        form: Option<SummaryForm>,
        text: String,
    },
}

pub enum Reply {
    /// One page of the grid, sent as soon as it arrives so TODOs show up before the whole list loads.
    /// `first` marks the start of a load (the UI replaces its list then).
    Page {
        first: bool,
        rows: Vec<Appointment>,
        total: Option<usize>,
    },
    /// A load finished (or failed partway).
    LoadDone(Result<()>),
    Prepared {
        key: String,
        result: Result<SummaryForm>,
    },
    /// Progress during a sign-in, for the status line.
    Notice(String),
    /// `text` comes back so a failed summary can be restored.
    Submitted {
        key: String,
        text: String,
        result: Result<String>,
    },
}

pub fn spawn(mut eab: Eab) -> (Sender<Job>, Receiver<Reply>) {
    let (job_tx, job_rx) = mpsc::channel::<Job>();
    let (reply_tx, reply_rx) = mpsc::channel();
    let notices = reply_tx.clone();
    eab.on_notice(move |msg| {
        let _ = notices.send(Reply::Notice(msg.to_string()));
    });
    std::thread::spawn(move || {
        for job in job_rx {
            let reply = match job {
                Job::Load => {
                    let mut first = true;
                    let result = summary::for_each_page(&eab, |page| {
                        let _ = reply_tx.send(Reply::Page {
                            first,
                            rows: page.rows,
                            total: page.total,
                        });
                        first = false;
                    });
                    Reply::LoadDone(result)
                }
                Job::Prepare { key, appt } => Reply::Prepared {
                    key,
                    result: summary::prepare(&eab, &appt),
                },
                Job::Submit {
                    key,
                    appt,
                    form,
                    text,
                } => {
                    let form = match form {
                        Some(form) => Ok(form),
                        None => summary::prepare(&eab, &appt),
                    };
                    let result = form.and_then(|form| summary::submit(&eab, &form, &text));
                    Reply::Submitted { key, text, result }
                }
            };
            if reply_tx.send(reply).is_err() {
                break;
            }
        }
    });
    (job_tx, reply_rx)
}
