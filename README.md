# Tutor Appointment Filler

A terminal app for filing appointment summaries in Compass.

## Install

### Nix (Linux, macOS)

```sh
nix run .                 # run from a checkout
nix profile install .     # or install it
```

With Home Manager, add the flake as an input and use its module, which installs `tas` and
writes the `.env` (and optionally `defaults.txt`) described under [Setup](#setup):

```nix
# flake.nix
inputs.tas = {
  url = "github:brysenPfingsten/tutor_appointment_filler";
  inputs.nixpkgs.follows = "nixpkgs";
};

# Home Manager config
imports = [ inputs.tas.homeManagerModules.default ];

programs.tas = {
  enable = true;
  userId = "1234567";
  # settings.EAB_FIREFOX = false;           # any other variable from Setup
  # defaults = [ "Worked on homework problems" ];
};
```

Don't put `EAB_SESSION` in it: everything Home Manager writes ends up in `/nix/store`,
which any user on the machine can read. Use the Firefox sign-in, or export `EAB_SESSION` in
your shell.

### Cargo (Linux, macOS, Windows)

Install Rust from [rustup.rs](https://rustup.rs), then from the repository:

```sh
cargo install --path .
```

This puts `tas` (`tas.exe` on Windows) in
`~/.cargo/bin`, which rustup adds to your `PATH`.

On Windows, rustup will offer to install the Visual Studio C++ build tools; accept, since
they're needed to compile. If the build then fails in `aws-lc-sys`, install CMake and NASM
and try again. Run the app from Windows Terminal.

## Setup

### Signing in

If you use **Firefox**, there's nothing to copy: the app reads your EAB session from
Firefox. When that session has expired, it opens EAB in Firefox, which usually signs you
straight back in through your school's login. If your school's login page asks for your
password or a two-factor code, complete it in Firefox and the app continues on its own
(it waits up to 5 minutes). Use a normal window, not a private one.

The app reads Firefox's session-restore file (`sessionstore-backups/recovery.jsonlz4` in
your profile), so session restore must be on, which it is by default. It checks every
profile it finds. To read a single profile, set `EAB_FIREFOX_PROFILE` to that profile's
directory. To turn the Firefox integration off, set `EAB_FIREFOX=false`.

**Other browsers** (or if you'd rather not use the Firefox integration): log in to EAB,
open the developer tools (F12), and copy the value of the `_campus_session` cookie. It's
under *Application* → *Cookies* in Chrome and Edge, or *Storage* in Firefox and Safari. On
Safari, first enable *Show features for web developers* in Settings → Advanced. Put it in
`EAB_SESSION`. It expires like any login, so copy a fresh one when the app says your
session has expired. `EAB_SESSION` takes priority over Firefox when set.

### Your user id

In the developer tools, switch to the *Network* tab and reload your staff home page. Find
the request named `recent_appointments_grid`; your id is the `id=` number in its URL.

### The .env file

Put the settings in a `.env` file (see `.env.example`):

```
EAB_USER_ID=1234567
# Only if you're not using Firefox:
# EAB_SESSION=paste-the-cookie-value-here
```

The app reads `.env` from the current directory, then from its config directory:

| OS      | Config directory                                        |
| ------- | ------------------------------------------------------- |
| Linux   | `~/.config/tutor_appointment_filler/`                   |
| macOS   | `~/Library/Application Support/tutor_appointment_filler/` |
| Windows | `%APPDATA%\tutor_appointment_filler\`                    |

Environment variables override both. In PowerShell that's
`$env:EAB_SESSION = "..."`; in bash or zsh, `export EAB_SESSION=...`.

Treat the session cookie like a password: anyone who has it is logged in as you. Keep
`.env` out of version control (it's already in `.gitignore`), and don't share HAR files
from the browser, which contain it too.

If your school isn't on `shu.campus.eab.com`, set `EAB_BASE_URL` to your EAB address.

## Usage

Run `tas` with no arguments to open the app. Appointments still
needing a summary are on the **TODO** page and filed ones are on **Done**. The newest are
at the top.

| Key        | Action                                            |
| ---------- | ------------------------------------------------- |
| `↑` `↓`    | Move                                              |
| `Tab`      | Switch between TODO and Done                      |
| `Enter`    | Write a summary (TODO) or show details (Done)     |
| `d`        | Submit one of your default summaries              |
| `/`        | Filter by student name; `Esc` clears it           |
| `r`        | Reload from EAB                                   |
| `q`        | Quit                                              |

In the editor, type the summary and press `Enter` to submit or `Esc` to cancel. Submitting
happens in the background, so you can move on to the next appointment right away. If EAB
rejects a summary, the appointment returns to TODO with your text saved.

There's also a plain command-line interface:

```sh
tas list               # appointments needing a summary
tas fill 1 -m "..."    # file one; previews and asks first
```

## Default summaries

`d` opens a list of canned summaries from `defaults.txt`, one per line. The app looks for
it in the current directory, then the config directory, and falls back to the copy built
into the app. Set `EAB_DEFAULTS_FILE` to use another path. The file is re-read every time
you press `d`, so edits apply without restarting.

## How times are filled in

The date and times come from the student's check-in and check-out in EAB, checked against
the appointment list before anything is submitted.

- **Daylight saving.** EAB displays recorded times using today's UTC offset, so visits
  from the other side of a clock change appear an hour off. The app corrects this and
  says so in the editor. Set `EAB_DST_FIX=false` if EAB fixes the problem.
- **Zero-length sessions.** EAB won't accept a session that ends when it starts, so the
  end is moved 15 minutes later.

## Limitations

- Only drop-in (kiosk) visits are supported. Scheduled appointments have to be filed in
  the browser.
- EAB's appointment list doesn't include summary text, so the Done page can't show what
  was written.
- Every summary is filed as In-Person.
