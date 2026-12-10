//! The owner command shared by relays' text and native command transports.

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Command {
    Set(bool),
    Help,
    OwnerOnly,
    OutsideWatch,
}

impl Command {
    pub(super) fn message(text: &str, bot_name: Option<&str>) -> Option<Self> {
        let text = text.trim_start();
        let (head, args) = text.split_once(char::is_whitespace).unwrap_or((text, ""));
        let addressed = head == "/superkit"
            || head
                .strip_prefix("/superkit@")
                .zip(bot_name)
                .is_some_and(|(to, bot)| to.eq_ignore_ascii_case(bot));
        addressed.then(|| Self::arguments(args))
    }

    pub(super) fn arguments(text: &str) -> Self {
        match text.trim() {
            "on" => Self::Set(true),
            "off" => Self::Set(false),
            _ => Self::Help,
        }
    }
}
