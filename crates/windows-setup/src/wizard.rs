use std::cell::RefCell;
use std::rc::Rc;
use std::sync::mpsc::TryRecvError;
use std::thread::{self, JoinHandle};

use winsafe::{self as win, co, gui, prelude::*};

use super::onboarding::{Completion, Event, Guide, Session, installed};
use super::{FIXTURE, Installation, TITLE, install};

const TIMER: usize = 1;
const WIDTH: i32 = 578;
const HEIGHT: i32 = 480;
const FOOTER: i32 = 425;
const LOG_LIMIT: usize = 16 * 1024;
const HIDDEN: co::WS = co::WS::CHILD;
const WELCOME: &str = "Set up Cataly and connect Discord in a few steps.\r\n\
    No administrator access or terminal commands are needed.";
const NEXT_STEPS: &str = "1.  Install Cataly for your Windows account.\r\n\r\n\
    2.  Connect your Discord bot now or come back later.\r\n\r\n\
    3.  Open the control panel in Discord.";

#[derive(Clone, Copy, PartialEq, Eq)]
enum Stage {
    Install,
    Installing,
    InstallFailed,
    Connect,
    Connecting,
    Choice,
    PlainPrompt,
    SecretPrompt,
    Apply,
    Acknowledge,
    ConnectFailed,
    Unconfirmed,
    Finish,
    Stopping,
}

impl Stage {
    fn can_connect(self) -> bool {
        matches!(
            self,
            Self::Connect | Self::ConnectFailed | Self::Unconfirmed
        )
    }
}

struct Wizard {
    step: gui::Label,
    status: gui::Label,
    next_steps: gui::Label,
    details: gui::Label,
    activity: gui::Edit,
    question: gui::Label,
    choices: gui::ComboBox,
    plain: gui::Edit,
    secret: gui::Edit,
    sign_in: gui::CheckBox,
    link: gui::Button,
    omp: gui::Button,
    update: gui::Button,
    close: gui::Button,
    action: gui::Button,
    stage: Stage,
    installer: Option<JoinHandle<Installation>>,
    installed: Option<Installation>,
    session: Option<Session>,
    log: String,
    notice: String,
    guide: Option<Guide>,
    completion: Option<Completion>,
    fault: Option<&'static str>,
}

impl Wizard {
    fn new(window: &gui::WindowMain) -> Self {
        brand(window);
        let action = gui::Button::new(
            window,
            gui::ButtonOpts {
                text: "&Install",
                position: gui::dpi(390, FOOTER),
                width: gui::dpi_x(164),
                height: gui::dpi_y(32),
                control_style: co::BS::DEFPUSHBUTTON,
                // IsDialogMessage routes Enter from a single-line edit to IDOK.
                ctrl_id: co::DLGID::OK.raw(),
                ..Default::default()
            },
        );
        Self {
            action,
            step: label(window, "Step 1 of 3  •  Install", 83, 24, true),
            status: label(window, WELCOME, 111, 46, true),
            next_steps: label(window, NEXT_STEPS, 190, 112, true),
            details: label(window, "Setup details", 206, 18, false),
            activity: gui::Edit::new(
                window,
                gui::EditOpts {
                    position: gui::dpi(24, 226),
                    width: gui::dpi_x(WIDTH - 48),
                    height: gui::dpi_y(98),
                    control_style: co::ES::MULTILINE | co::ES::AUTOVSCROLL | co::ES::READONLY,
                    window_style: HIDDEN | co::WS::TABSTOP | co::WS::VSCROLL,
                    ..Default::default()
                },
            ),
            question: label(window, "", 330, 38, false),
            choices: gui::ComboBox::new(
                window,
                gui::ComboBoxOpts {
                    position: gui::dpi(24, 370),
                    width: gui::dpi_x(WIDTH - 48),
                    control_style: co::CBS::DROPDOWN | co::CBS::AUTOHSCROLL,
                    window_style: HIDDEN | co::WS::TABSTOP | co::WS::VSCROLL,
                    ..Default::default()
                },
            ),
            plain: edit(window, co::ES::AUTOHSCROLL),
            secret: edit(window, co::ES::AUTOHSCROLL | co::ES::PASSWORD),
            sign_in: gui::CheckBox::new(
                window,
                gui::CheckBoxOpts {
                    text: "Start Cataly when I sign in to Windows",
                    position: gui::dpi(24, 365),
                    size: gui::dpi(480, 28),
                    window_style: HIDDEN | co::WS::TABSTOP,
                    ..Default::default()
                },
            ),
            link: button(window, "", 24, 162, 198, false),
            omp: button(window, "Get OMP", 230, 162, 106, false),
            update: button(window, "&Install / Update", 24, FOOTER, 176, false),
            close: button(window, "Cancel", 258, FOOTER, 124, true),
            stage: Stage::Install,
            installer: None,
            installed: None,
            session: None,
            log: String::new(),
            notice: String::new(),
            guide: None,
            completion: None,
            fault: None,
        }
    }

    fn initialize(&mut self) -> win::AnyResult<()> {
        self.plain.limit_text(Some(1024));
        self.secret.limit_text(Some(1024));
        // Win32 includes the expanded list in the control's requested height.
        self.choices.hwnd().SetWindowPos(
            win::HwndPlace::None,
            win::POINT::default(),
            win::SIZE::with(gui::dpi_x(WIDTH - 48), gui::dpi_y(244)),
            co::SWP::NOMOVE | co::SWP::NOZORDER | co::SWP::NOACTIVATE,
        )?;
        if !FIXTURE && installed() {
            self.installed = Some(Ok(String::new()));
            self.screen(Stage::Connect)?;
            self.action.hwnd().SetFocus();
        }
        Ok(())
    }

    fn screen(&mut self, stage: Stage) -> win::AnyResult<()> {
        let (step, status, action, close) = match stage {
            Stage::Install => ("Install", WELCOME, "&Install", "Cancel"),
            Stage::Installing => (
                "Install",
                "Verifying the signed release and installing Cataly. Please wait.",
                "&Install",
                "",
            ),
            Stage::InstallFailed => (
                "Install",
                "Cataly could not be installed. Review the details below, then try again.",
                "&Retry",
                "Close",
            ),
            Stage::Connect => (
                "Connect",
                "Cataly is installed. Connect Discord to set up its control panel. If you skip, reopen this same Cataly Setup download to connect later.",
                "&Connect Discord",
                "Skip for now",
            ),
            Stage::Connecting | Stage::Choice | Stage::PlainPrompt | Stage::Acknowledge => (
                "Connect",
                "Follow the steps below to connect Discord. Keep this window open while setup is running.",
                "&Continue",
                "Stop Setup",
            ),
            Stage::SecretPrompt => (
                "Connect",
                "Open the Discord Developer Portal. Create or choose your application, then open Bot to get its token.",
                "&Continue",
                "Stop Setup",
            ),
            Stage::Apply => (
                "Connect",
                "Review the settings below before saving them.",
                "&Apply",
                "Stop Setup",
            ),
            Stage::ConnectFailed => (
                "Connect",
                "Discord setup did not finish. Cataly remains installed. Review the details below, then try again.",
                "&Retry",
                "Close",
            ),
            Stage::Unconfirmed => (
                "Connect",
                "Cataly started, but Discord setup needs attention. Review the details below before retrying.",
                "&Retry",
                "Close",
            ),
            Stage::Finish => (
                "Finish",
                "Cataly is installed and its control panel is ready. Open the panel in Discord to get started.",
                "&Finish",
                "",
            ),
            Stage::Stopping => (
                "Connect",
                "Waiting for Discord setup to stop. Cataly remains installed and saved changes are kept.",
                "",
                "",
            ),
        };
        let number = match step {
            "Install" => 1,
            "Finish" => 3,
            _ => 2,
        };
        self.stage = stage;
        self.step
            .hwnd()
            .SetWindowText(&format!("Step {number} of 3  •  {step}"))?;
        self.status.hwnd().SetWindowText(status)?;
        self.action.hwnd().SetWindowText(action)?;
        self.close.hwnd().SetWindowText(close)?;
        self.details
            .hwnd()
            .SetWindowText(if stage == Stage::Finish {
                "Things to check"
            } else {
                "Setup details"
            })?;
        self.refresh_controls(!action.is_empty(), !close.is_empty());
        self.update_link()
    }

    fn refresh_controls(&self, show_action: bool, show_close: bool) {
        let stage = self.stage;
        show(self.action.hwnd(), show_action);
        self.action
            .hwnd()
            .EnableWindow(!matches!(stage, Stage::Installing | Stage::Connecting));
        show(self.close.hwnd(), show_close);
        let can_connect = stage.can_connect();
        show(self.update.hwnd(), can_connect);
        show(self.next_steps.hwnd(), stage == Stage::Install);
        let show_details = matches!(
            stage,
            Stage::InstallFailed
                | Stage::Connecting
                | Stage::Choice
                | Stage::PlainPrompt
                | Stage::SecretPrompt
                | Stage::Apply
                | Stage::Acknowledge
                | Stage::ConnectFailed
                | Stage::Unconfirmed
                | Stage::Stopping
        ) || stage == Stage::Finish && !self.log.is_empty();
        show(self.details.hwnd(), show_details);
        show(self.activity.hwnd(), show_details);
        show(
            self.question.hwnd(),
            matches!(
                stage,
                Stage::Choice
                    | Stage::PlainPrompt
                    | Stage::SecretPrompt
                    | Stage::Apply
                    | Stage::Acknowledge
            ),
        );
        show(self.plain.hwnd(), stage == Stage::PlainPrompt);
        show(self.choices.hwnd(), stage == Stage::Choice);
        show(self.secret.hwnd(), stage == Stage::SecretPrompt);
        show(self.sign_in.hwnd(), can_connect);
        show(self.omp.hwnd(), can_connect);
    }

    fn update_link(&self) -> win::AnyResult<()> {
        let label = if self.stage == Stage::Finish {
            "Open Discord Panel"
        } else if self.stage == Stage::Stopping {
            ""
        } else {
            match &self.guide {
                Some(Guide::Portal) => "Discord Developer Portal",
                Some(Guide::Invite(_)) => "Invite bot",
                None => "",
            }
        };
        self.link.hwnd().SetWindowText(label)?;
        show(self.link.hwnd(), !label.is_empty());
        Ok(())
    }

    fn link_url(&self) -> Option<&str> {
        if self.stage == Stage::Finish {
            if let Some(Completion::Panel(url)) = &self.completion {
                return Some(url);
            }
            None
        } else {
            self.guide.as_ref().map(Guide::url)
        }
    }

    fn action(&mut self) -> win::AnyResult<bool> {
        match self.stage {
            Stage::Install | Stage::InstallFailed => self.begin_install()?,
            Stage::Connect | Stage::ConnectFailed | Stage::Unconfirmed => self.connect()?,
            Stage::Choice => {
                let answer = self.choices.hwnd().GetWindowText()?;
                self.choices.items().delete_all();
                self.send_answer(match answer.as_str() {
                    "Keep current setting" | "Panel only (no chat)" => String::new(),
                    _ => answer,
                })?;
            }
            Stage::PlainPrompt | Stage::SecretPrompt => self.answer()?,
            Stage::Apply => self.send_answer("y".into())?,
            Stage::Acknowledge => self.send_answer(String::new())?,
            Stage::Finish => return Ok(true),
            Stage::Installing | Stage::Connecting | Stage::Stopping => {}
        }
        Ok(false)
    }

    fn begin_install(&mut self) -> win::AnyResult<()> {
        match thread::Builder::new().spawn(install) {
            Ok(worker) => {
                self.installer = Some(worker);
                self.screen(Stage::Installing)?;
            }
            Err(err) => {
                self.complete_install(Err(format!("Cannot start the signed installer: {err}")))?;
            }
        }
        Ok(())
    }

    fn complete_install(&mut self, result: Installation) -> win::AnyResult<bool> {
        let stage = match &result {
            Ok(_) if !FIXTURE => Stage::Connect,
            Ok(_) => {
                self.installed = Some(result);
                // Preserve the fixture's install-only completion message.
                return Ok(true);
            }
            Err(error) => {
                self.log.clear();
                self.append_log(error);
                self.redraw_log()?;
                Stage::InstallFailed
            }
        };
        self.installed = Some(result);
        self.screen(stage)?;
        self.action.hwnd().SetFocus();
        Ok(false)
    }

    fn connect(&mut self) -> win::AnyResult<()> {
        self.choices.items().delete_all();
        self.guide = None;
        self.completion = None;
        self.fault = None;
        self.log.clear();
        self.notice.clear();
        self.redraw_log()?;
        match Session::start(self.sign_in.is_checked()) {
            Ok(session) => {
                self.session = Some(session);
                self.screen(Stage::Connecting)?;
                self.activity.hwnd().SetFocus();
            }
            Err(err) => {
                self.complete_connect(Err(format!("Cannot start Discord setup: {err}")))?;
            }
        }
        Ok(())
    }

    fn answer(&mut self) -> win::AnyResult<()> {
        let edit = if self.stage == Stage::SecretPrompt {
            &self.secret
        } else {
            &self.plain
        };
        let answer = edit.text()?;
        if answer.contains(['\r', '\n']) {
            self.question
                .hwnd()
                .SetWindowText("Enter your answer on one line.")?;
            return Ok(());
        }
        edit.set_text("")?;
        self.send_answer(answer)
    }

    fn send_answer(&mut self, answer: String) -> win::AnyResult<()> {
        if self
            .session
            .as_ref()
            .is_none_or(|session| !session.answer(answer))
        {
            self.append_log("Cataly closed before it could receive the answer.");
            self.redraw_log()?;
        }
        self.screen(Stage::Connecting)?;
        self.activity.hwnd().SetFocus();
        Ok(())
    }

    fn prompt(&mut self, secret: bool, text: &str) -> win::AnyResult<()> {
        let text = visible(text);
        let (stage, question) = match (secret, text.as_str()) {
            (true, "Bot token (not shown):") => (
                Stage::SecretPrompt,
                "Paste your Discord bot token here. It stays hidden.",
            ),
            (true, text) => (Stage::SecretPrompt, text),
            (false, text) if text.starts_with("Discord voice:") => {
                self.choices.items().add(&[
                    "Keep current setting",
                    "OpenAI",
                    "Gemini",
                    "Codex",
                    "Off",
                ])?;
                self.choices.items().select(Some(0));
                (
                    Stage::Choice,
                    "OpenAI and Gemini bill your API key. Codex uses your subscription.",
                )
            }
            (false, text)
                if text.starts_with("Chat model:") && self.choices.items().count()? > 0 =>
            {
                self.choices.items().add(&["Panel only (no chat)"])?;
                let prompt = if text.contains("N/P:") {
                    "Select a chat model or enter provider/id. N/P: next/previous page."
                } else {
                    "Select a chat model or enter provider/id. Leave blank for panel only."
                };
                (Stage::Choice, prompt)
            }
            (false, "Apply these changes? [Y/n]") => (Stage::Apply, "Apply these changes?"),
            (false, "Press Enter once it is on:") => (
                Stage::Acknowledge,
                "Continue once you have saved the Message Content Intent in Discord.",
            ),
            (false, text) => (Stage::PlainPrompt, text),
        };
        self.append_log(question);
        self.question.hwnd().SetWindowText(question)?;
        let voice_key = secret && question.contains("voice API key");
        if voice_key || stage == Stage::Choice {
            self.guide = None;
        }
        self.screen(stage)?;
        if voice_key {
            self.status.hwnd().SetWindowText(
                "Use the voice provider's API key, not your Discord bot token. Calls are billed to this key.",
            )?;
        }
        match stage {
            Stage::Choice => {
                self.choices.hwnd().SetFocus();
            }
            Stage::PlainPrompt | Stage::SecretPrompt => {
                let edit = if secret { &self.secret } else { &self.plain };
                edit.set_text("")?;
                edit.hwnd().SetFocus();
            }
            _ => {
                self.action.hwnd().SetFocus();
            }
        }
        Ok(())
    }

    fn append_log(&mut self, text: &str) {
        for line in text.split('\n') {
            self.log.push_str(&visible(line));
            self.log.push_str("\r\n");
        }
        if self.log.len() > LOG_LIMIT {
            let cut = self.log.ceil_char_boundary(self.log.len() - LOG_LIMIT);
            self.log.drain(..cut);
        }
    }

    fn redraw_log(&self) -> win::AnyResult<()> {
        self.activity.set_text(&self.log)?;
        self.activity.set_selection(i32::MAX, i32::MAX);
        Ok(())
    }

    fn complete_connect(&mut self, result: Result<(), String>) -> win::AnyResult<()> {
        self.session = None;
        self.plain.set_text("")?;
        self.secret.set_text("")?;
        let stage = if let Some(fault) = self.fault.take() {
            self.append_log(fault);
            Stage::ConnectFailed
        } else if let Some(Completion::Unconfirmed(reason)) = &self.completion {
            let reason = reason.clone();
            self.append_log(&reason);
            Stage::Unconfirmed
        } else {
            match result {
                Ok(()) if matches!(self.completion, Some(Completion::Panel(_))) => Stage::Finish,
                Ok(()) => {
                    self.append_log("Cataly stopped without confirming the Discord panel. Retry setup to confirm it.");
                    Stage::ConnectFailed
                }
                Err(error) => {
                    self.append_log(&error);
                    Stage::ConnectFailed
                }
            }
        };
        if stage == Stage::Finish {
            self.log.clear();
            let notice = std::mem::take(&mut self.notice);
            if !notice.is_empty() {
                self.append_log(&notice);
            }
        }
        self.redraw_log()?;
        self.screen(stage)?;
        self.action.hwnd().SetFocus();
        Ok(())
    }

    fn tick(&mut self) -> win::AnyResult<bool> {
        if self.installer.as_ref().is_some_and(JoinHandle::is_finished)
            && let Some(worker) = self.installer.take()
        {
            return self.complete_install(
                worker
                    .join()
                    .unwrap_or_else(|_| Err("The signed installer stopped unexpectedly.".into())),
            );
        }
        let mut changed = false;
        for _ in 0..64 {
            let Some(session) = &self.session else { break };
            match session.receive() {
                Ok(Event::End(result)) => {
                    if self.stage == Stage::Stopping {
                        self.session = None;
                        return Ok(true);
                    }
                    self.complete_connect(result)?;
                    return Ok(false);
                }
                Err(TryRecvError::Disconnected) => {
                    if self.stage == Stage::Stopping {
                        self.session = None;
                        return Ok(true);
                    }
                    self.complete_connect(Err(
                        "Discord setup stopped unexpectedly. Please retry.".into(),
                    ))?;
                    return Ok(false);
                }
                Err(TryRecvError::Empty) => break,
                // While stopping, drain the channel without displaying new prompts.
                _ if self.stage == Stage::Stopping => {}
                Ok(Event::Log(text)) => {
                    self.append_log(&text);
                    changed = true;
                }
                Ok(_) if self.fault.is_some() => {}
                Ok(Event::Model(model))
                    if self.stage == Stage::Connecting && self.completion.is_none() =>
                {
                    self.choices.items().add(&[model])?;
                }
                Ok(Event::Prompt { secret, text })
                    if self.stage == Stage::Connecting && self.completion.is_none() =>
                {
                    self.prompt(secret, &text)?;
                    changed = true;
                }
                Ok(Event::Guide(guide)) => {
                    self.guide = Some(guide);
                    self.update_link()?;
                }
                Ok(Event::Notice(notice))
                    if self.stage == Stage::Connecting && self.completion.is_none() =>
                {
                    self.append_log(&notice);
                    if self.notice.len() < LOG_LIMIT {
                        if !self.notice.is_empty() {
                            self.notice.push('\n');
                        }
                        self.notice.push_str(&notice);
                    }
                    changed = true;
                }
                Ok(Event::Completion(completion))
                    if self.stage == Stage::Connecting && self.completion.is_none() =>
                {
                    self.completion = Some(completion);
                }
                Ok(Event::Fault(fault)) => {
                    self.stop_for_fault(fault)?;
                }
                Ok(
                    Event::Model(_)
                    | Event::Prompt { .. }
                    | Event::Notice(_)
                    | Event::Completion(_),
                ) => {
                    self.stop_for_fault(
                        "Cataly sent setup steps out of order. Close Setup and try the installer again.",
                    )?;
                }
            }
        }
        if changed {
            self.redraw_log()?;
        }
        Ok(false)
    }

    fn stop_for_fault(&mut self, fault: &'static str) -> win::AnyResult<()> {
        self.fault = Some(fault);
        if let Some(session) = &self.session {
            session.stop();
        }
        self.plain.set_text("")?;
        self.secret.set_text("")?;
        self.screen(Stage::Connecting)
    }

    fn request_close(&mut self) -> win::AnyResult<bool> {
        if self.stage == Stage::Installing
            || self.stage == Stage::Stopping && self.session.is_some()
        {
            return Ok(false);
        }
        if let Some(session) = &self.session {
            session.stop();
            self.secret.set_text("")?;
            self.plain.set_text("")?;
            self.screen(Stage::Stopping)?;
            return Ok(false);
        }
        Ok(true)
    }
}

fn visible(text: &str) -> String {
    text.chars()
        .filter(|c| !c.is_control() || *c == '\t')
        .collect()
}

fn show(control: &win::HWND, visible: bool) {
    control.ShowWindow(if visible {
        co::SW::SHOWNA
    } else {
        co::SW::HIDE
    });
}

fn label(window: &gui::WindowMain, text: &str, y: i32, height: i32, visible: bool) -> gui::Label {
    gui::Label::new(
        window,
        gui::LabelOpts {
            text,
            position: gui::dpi(24, y),
            size: gui::dpi(WIDTH - 48, height),
            window_style: if visible {
                HIDDEN | co::WS::VISIBLE
            } else {
                HIDDEN
            },
            ..Default::default()
        },
    )
}

fn button(
    window: &gui::WindowMain,
    text: &str,
    x: i32,
    y: i32,
    width: i32,
    visible: bool,
) -> gui::Button {
    let style = HIDDEN | co::WS::TABSTOP;
    gui::Button::new(
        window,
        gui::ButtonOpts {
            text,
            position: gui::dpi(x, y),
            width: gui::dpi_x(width),
            height: gui::dpi_y(32),
            window_style: if visible {
                style | co::WS::VISIBLE
            } else {
                style
            },
            ..Default::default()
        },
    )
}

fn edit(window: &gui::WindowMain, control_style: co::ES) -> gui::Edit {
    gui::Edit::new(
        window,
        gui::EditOpts {
            position: gui::dpi(24, 370),
            width: gui::dpi_x(WIDTH - 48),
            control_style,
            window_style: HIDDEN | co::WS::TABSTOP,
            ..Default::default()
        },
    )
}

fn open_link(window: &gui::WindowMain, url: &str) {
    let opened = win::CoInitializeEx(co::COINIT::APARTMENTTHREADED | co::COINIT::DISABLE_OLE1DDE)
        .map_err(|err| err.to_string())
        .and_then(|_apartment| {
            window
                .hwnd()
                .ShellExecute("open", url, None, None, co::SW::SHOWNORMAL)
                .map_err(|err| err.to_string())
        });
    if let Err(err) = opened {
        let _ = window.hwnd().MessageBox(
            &format!("Could not open your web browser: {err}\n\nCopy this address into your browser:\n{url}"),
            TITLE,
            co::MB::ICONWARNING,
        );
    }
}

fn brand(window: &gui::WindowMain) {
    let _icon = gui::Label::new(
        window,
        gui::LabelOpts {
            text: "#101",
            position: gui::dpi(24, 21),
            size: gui::dpi(36, 36),
            control_style: co::SS::ICON | co::SS::CENTERIMAGE,
            ..Default::default()
        },
    );
    let _divider = gui::Label::new(
        window,
        gui::LabelOpts {
            text: "",
            position: gui::dpi(24, 65),
            size: gui::dpi(WIDTH - 48, 2),
            control_style: co::SS::ETCHEDHORZ,
            ..Default::default()
        },
    );
    window.on().wm(co::WM::PAINT, {
        let window = window.clone();
        move |_| paint_title(window.hwnd())
    });
}

fn paint_title(window: &win::HWND) -> win::AnyResult<isize> {
    let paint = window.BeginPaint()?;
    let mut font = win::LOGFONT::new_face(-gui::dpi_y(26), "Segoe UI");
    font.lfWeight = co::FW::SEMIBOLD;
    let font = win::HFONT::CreateFontIndirect(&font)?;
    let _selected = paint.SelectObject(&*font)?;
    paint.SetBkMode(co::BKMODE::TRANSPARENT)?;
    paint.SetTextColor(win::GetSysColor(co::COLOR::BTNTEXT))?;
    let mut bounds = win::RECT {
        left: gui::dpi_x(76),
        top: gui::dpi_y(15),
        right: gui::dpi_x(WIDTH - 24),
        bottom: gui::dpi_y(56),
    };
    paint.DrawText(TITLE, &mut bounds, co::DT::SINGLELINE | co::DT::VCENTER)?;
    Ok(0)
}

pub(super) fn run() -> win::AnyResult<Option<Installation>> {
    let window = gui::WindowMain::new(gui::WindowMainOpts {
        title: TITLE,
        size: gui::dpi(WIDTH, HEIGHT),
        class_icon: gui::Icon::Id(101),
        ..Default::default()
    });
    let wizard = Wizard::new(&window);
    let (action, close, link, omp, update) = (
        wizard.action.clone(),
        wizard.close.clone(),
        wizard.link.clone(),
        wizard.omp.clone(),
        wizard.update.clone(),
    );
    let wizard = Rc::new(RefCell::new(wizard));
    action.on().bn_clicked({
        let wizard = wizard.clone();
        let window = window.clone();
        move || {
            if wizard.borrow_mut().action()? {
                window.close();
            }
            Ok(())
        }
    });
    close.on().bn_clicked({
        let window = window.clone();
        move || {
            window.close();
            Ok(())
        }
    });
    link.on().bn_clicked({
        let wizard = wizard.clone();
        let window = window.clone();
        move || {
            let url = wizard.borrow().link_url().map(str::to_owned);
            if let Some(url) = url {
                open_link(&window, &url);
            }
            Ok(())
        }
    });
    omp.on().bn_clicked({
        let window = window.clone();
        move || {
            open_link(&window, "https://omp.sh");
            Ok(())
        }
    });
    update.on().bn_clicked({
        let wizard = wizard.clone();
        move || {
            let mut wizard = wizard.borrow_mut();
            if wizard.stage.can_connect() {
                wizard.begin_install()?;
            }
            Ok(())
        }
    });
    window.on().wm_create({
        let wizard = wizard.clone();
        let window = window.clone();
        move |_| {
            wizard.borrow_mut().initialize()?;
            window.hwnd().SetTimer(TIMER, 100, None)?;
            Ok(0)
        }
    });
    window.on().wm_timer(TIMER, {
        let wizard = wizard.clone();
        let window = window.clone();
        move || {
            if wizard.borrow_mut().tick()? {
                window.close();
            }
            Ok(())
        }
    });
    window.on().wm(co::WM::CLOSE, {
        let wizard = wizard.clone();
        let window = window.clone();
        move |_| {
            if wizard.borrow_mut().request_close()? {
                window.hwnd().DestroyWindow()?;
            }
            Ok(0)
        }
    });
    let result = window.run_main(None);
    let mut wizard = wizard.borrow_mut();
    if let Some(worker) = wizard.installer.take() {
        // Do not return partway through the signed install on a window error.
        let _ = worker.join();
    }
    if let Some(session) = wizard.session.take() {
        session.stop_and_wait();
    }
    result?;
    Ok(wizard.installed.take())
}
