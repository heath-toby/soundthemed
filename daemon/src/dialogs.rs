//! Message dialog sounds via the accessibility bus (AT-SPI).
//!
//! Plays a sound when a program opens a message box: an error, a
//! warning, a question, an information dialog, or a message of no
//! particular kind.
//!
//! How much is known depends on the toolkit that drew the dialog:
//!   - GTK3 message dialogs (and the native message boxes of Electron
//!     and Chromium programs) are alerts named after their type, so
//!     the type is exact, unless the program gave the dialog a title.
//!   - Qt message boxes are alerts, but their icon is not exposed.
//!   - GTK4 and libadwaita have no dialog types at all, and announce
//!     nothing when a dialog opens; it is found when keyboard focus
//!     lands on one of its buttons. A message box is recognised by
//!     its shape: a dialog holding nothing but text and buttons.
//!
//! Where the type is not exposed it is guessed from the dialog's text
//! (`dialog_guess_type` in the config), falling back to the generic
//! `dialog-message` sound.
//!
//! Programs only describe their windows on the accessibility bus when
//! accessibility is switched on for the session (a screen reader
//! running, or the toolkit-accessibility setting); without it this
//! source stays silent.

use futures_util::StreamExt;
use soundthemed_shared::sound_ids::SoundEvent;
use std::collections::{HashMap, VecDeque};
use std::ffi::{CStr, CString};
use std::time::{Duration, Instant};
use tokio::sync::mpsc;
use zbus::zvariant::OwnedObjectPath;
use zbus::{Connection, MatchRule, MessageStream};

// AT-SPI role numbers (atspi-constants.h)
const ROLE_ALERT: u32 = 2;
const ROLE_DIALOG: u32 = 16;
const ROLE_FRAME: u32 = 23;
const ROLE_BUTTON: u32 = 43;
const ROLE_WINDOW: u32 = 69;
const ROLE_APPLICATION: u32 = 75;

/// How far up from a focused button its dialog is looked for.
const MAX_ANCESTORS: usize = 12;

/// Roles a message box may contain besides its buttons: layout
/// containers and static text and pictures. Anything else (an entry,
/// a list, a check box) makes the dialog a form, not a message.
const PASSIVE_ROLES: &[u32] = &[
    20,  // filler
    26,  // icon
    27,  // image
    29,  // label
    39,  // panel
    49,  // scroll pane
    50,  // separator
    73,  // paragraph
    83,  // heading
    85,  // section
    99,  // grouping
    116, // static
];

/// How much of a dialog is read before giving up on it.
const MAX_NODES: usize = 60;

/// How long one dialog may take to describe itself.
const INSPECT_TIMEOUT: Duration = Duration::from_secs(2);

/// A dialog that was already looked at is not looked at again for
/// this long (a GTK3 alert reports itself several ways, and every
/// dialog reports again whenever focus moves inside it).
const ANNOUNCED_TTL: Duration = Duration::from_secs(600);

#[derive(Debug, Clone, Copy, PartialEq)]
enum Kind {
    Information,
    Warning,
    Question,
    Error,
    Message,
}

impl Kind {
    fn sound_id(self) -> &'static str {
        match self {
            Self::Information => "dialog-information",
            Self::Warning => "dialog-warning",
            Self::Question => "dialog-question",
            Self::Error => "dialog-error",
            Self::Message => "dialog-message",
        }
    }
}

/// The names GTK3 gives its typed message dialogs, and the labels of
/// Yes and No buttons, in English and in the session's language.
struct TypeNames {
    kinds: Vec<(String, Kind)>,
    yes: Vec<String>,
    no: Vec<String>,
}

impl TypeNames {
    fn load() -> Self {
        // Button labels carry an underscore before their access key
        let button = |label: &str| {
            let mut labels = vec![label.replace('_', "")];
            if let Some(local) = gtk3_translation(label).map(|l| l.replace('_', "")) {
                labels.push(local);
            }
            labels
        };
        let mut names = Vec::new();
        for (name, kind) in [
            ("Information", Kind::Information),
            ("Warning", Kind::Warning),
            ("Question", Kind::Question),
            ("Error", Kind::Error),
        ] {
            names.push((name.to_string(), kind));
            if let Some(local) = gtk3_translation(name).filter(|l| l != name) {
                names.push((local, kind));
            }
        }
        Self {
            kinds: names,
            yes: button("_Yes"),
            no: button("_No"),
        }
    }

    /// The type a dialog's name or title states outright.
    fn kind(&self, name: &str) -> Option<Kind> {
        self.kinds.iter().find(|(n, _)| n == name).map(|(_, k)| *k)
    }

    /// Whether the buttons offer a yes-or-no choice.
    fn yes_no(&self, buttons: &[String]) -> bool {
        let has = |labels: &[String]| buttons.iter().any(|b| labels.contains(b));
        has(&self.yes) && has(&self.no)
    }
}

unsafe extern "C" {
    fn dgettext(domain: *const libc::c_char, msgid: *const libc::c_char) -> *mut libc::c_char;
}

/// GTK3's translation of one of its own strings.
fn gtk3_translation(msgid: &str) -> Option<String> {
    let domain = CString::new("gtk30").ok()?;
    let id = CString::new(msgid).ok()?;
    // SAFETY: both arguments are valid C strings; dgettext returns
    // either `id` itself or a string owned by the message catalogue.
    let translated = unsafe {
        libc::setlocale(libc::LC_ALL, c"".as_ptr());
        let ptr = dgettext(domain.as_ptr(), id.as_ptr());
        if ptr.is_null() {
            return None;
        }
        CStr::from_ptr(ptr).to_str().ok()?.to_string()
    };
    Some(translated)
}

/// Guess what a dialog is about from its text and buttons.
fn guess_kind(texts: &[String], yes_no: bool) -> Kind {
    let lower: Vec<String> = texts.iter().map(|t| t.to_lowercase()).collect();
    let mentions = |words: &[&str]| lower.iter().any(|t| words.iter().any(|w| t.contains(w)));
    let asks = |t: &String| t.trim_end().ends_with('?') || t.contains("? ") || t.contains("?\n");

    if mentions(&[
        "error",
        "failed",
        "failure",
        "could not",
        "couldn't",
        "unable to",
        "critical",
    ]) {
        Kind::Error
    } else if mentions(&["warning"]) {
        Kind::Warning
    } else if yes_no || lower.iter().any(asks) {
        Kind::Question
    } else {
        Kind::Message
    }
}

/// One accessible object: the program's bus name and the object path.
type Object = (String, OwnedObjectPath);

async fn role(conn: &Connection, (dest, path): &Object) -> zbus::Result<u32> {
    conn.call_method(
        Some(dest.as_str()),
        path,
        Some("org.a11y.atspi.Accessible"),
        "GetRole",
        &(),
    )
    .await?
    .body()
    .deserialize()
}

async fn name(conn: &Connection, (dest, path): &Object) -> String {
    let reply = conn
        .call_method(
            Some(dest.as_str()),
            path,
            Some("org.freedesktop.DBus.Properties"),
            "Get",
            &("org.a11y.atspi.Accessible", "Name"),
        )
        .await;
    reply
        .ok()
        .and_then(|r| r.body().deserialize::<zbus::zvariant::OwnedValue>().ok())
        .and_then(|v| String::try_from(v).ok())
        .unwrap_or_default()
}

async fn parent(conn: &Connection, (dest, path): &Object) -> Option<Object> {
    let reply = conn
        .call_method(
            Some(dest.as_str()),
            path,
            Some("org.freedesktop.DBus.Properties"),
            "Get",
            &("org.a11y.atspi.Accessible", "Parent"),
        )
        .await
        .ok()?;
    let value = reply
        .body()
        .deserialize::<zbus::zvariant::OwnedValue>()
        .ok()?;
    Object::try_from(value).ok()
}

/// The alert or dialog a focused button belongs to, if any.
async fn enclosing_dialog(conn: &Connection, button: &Object) -> Option<Object> {
    if role(conn, button).await.ok()? != ROLE_BUTTON {
        return None;
    }
    let mut object = parent(conn, button).await?;
    for _ in 0..MAX_ANCESTORS {
        match role(conn, &object).await.ok()? {
            ROLE_ALERT | ROLE_DIALOG => return Some(object),
            ROLE_FRAME | ROLE_WINDOW | ROLE_APPLICATION => return None,
            _ => object = parent(conn, &object).await?,
        }
    }
    None
}

async fn children(conn: &Connection, (dest, path): &Object) -> Vec<Object> {
    let reply = conn
        .call_method(
            Some(dest.as_str()),
            path,
            Some("org.a11y.atspi.Accessible"),
            "GetChildren",
            &(),
        )
        .await;
    reply
        .ok()
        .and_then(|r| r.body().deserialize::<Vec<Object>>().ok())
        .unwrap_or_default()
}

/// What a dialog holds: its texts (its own name first), and whether
/// it is made of nothing but text and buttons.
struct Contents {
    texts: Vec<String>,
    buttons: Vec<String>,
    only_message: bool,
}

async fn read_contents(conn: &Connection, dialog: &Object) -> Contents {
    let mut contents = Contents {
        texts: Vec::new(),
        buttons: Vec::new(),
        only_message: true,
    };
    let own_name = name(conn, dialog).await;
    if !own_name.is_empty() {
        contents.texts.push(own_name);
    }

    let mut queue: VecDeque<Object> = children(conn, dialog).await.into();
    let mut seen = 0;
    while let Some(object) = queue.pop_front() {
        seen += 1;
        if seen > MAX_NODES {
            contents.only_message = false;
            break;
        }
        let Ok(role) = role(conn, &object).await else {
            continue;
        };
        if role == ROLE_BUTTON {
            contents.buttons.push(name(conn, &object).await);
            // A button's label is part of the button, not more content
            continue;
        }
        if !PASSIVE_ROLES.contains(&role) {
            contents.only_message = false;
            break;
        }
        let text = name(conn, &object).await;
        if !text.is_empty() {
            contents.texts.push(text);
        }
        queue.extend(children(conn, &object).await);
    }
    contents
}

/// Decide whether an object that just appeared is a message box, and
/// of which kind.
async fn classify(
    conn: &Connection,
    object: &Object,
    names: &TypeNames,
    guess: bool,
) -> Option<Kind> {
    let role = role(conn, object).await.ok()?;
    if role != ROLE_ALERT && role != ROLE_DIALOG {
        return None;
    }

    let contents = read_contents(conn, object).await;
    if role == ROLE_DIALOG
        && !(contents.only_message && !contents.buttons.is_empty() && !contents.texts.is_empty())
    {
        // An ordinary dialog: preferences, a file chooser, a form
        return None;
    }
    log::debug!(
        "dialogs: texts {:?}, buttons {:?}",
        contents.texts,
        contents.buttons
    );

    // The dialog's own name comes first; GTK3 names a typed message
    // dialog after its type, and some programs title theirs that way.
    if let Some(kind) = contents.texts.first().and_then(|name| names.kind(name)) {
        return Some(kind);
    }
    Some(if guess {
        guess_kind(&contents.texts, names.yes_no(&contents.buttons))
    } else {
        Kind::Message
    })
}

/// Start watching for message dialogs.
pub async fn watch(tx: mpsc::Sender<SoundEvent>, guess: bool) {
    if let Err(e) = watch_inner(tx, guess).await {
        log::info!("dialogs: accessibility bus not available ({e}), skipping");
    }
}

/// Connect to the accessibility bus, whose address the session bus
/// hands out.
async fn accessibility_bus() -> zbus::Result<Connection> {
    let session = Connection::session().await?;
    let address: String = session
        .call_method(
            Some("org.a11y.Bus"),
            "/org/a11y/bus",
            Some("org.a11y.Bus"),
            "GetAddress",
            &(),
        )
        .await?
        .body()
        .deserialize()?;
    zbus::connection::Builder::address(address.as_str())?
        .build()
        .await
}

async fn watch_inner(tx: mpsc::Sender<SoundEvent>, guess: bool) -> zbus::Result<()> {
    let conn = accessibility_bus().await?;

    // Programs only send the events somebody has asked for
    for event in [
        "window:create",
        "window:activate",
        "window:destroy",
        "object:state-changed:focused",
    ] {
        let registered = conn
            .call_method(
                Some("org.a11y.atspi.Registry"),
                "/org/a11y/atspi/registry",
                Some("org.a11y.atspi.Registry"),
                "RegisterEvent",
                &(event, Vec::<String>::new()),
            )
            .await;
        if let Err(e) = registered {
            log::debug!("dialogs: could not register for {event}: {e}");
        }
    }

    let window_rule = MatchRule::builder()
        .msg_type(zbus::message::Type::Signal)
        .interface("org.a11y.atspi.Event.Window")?
        .build();
    let focus_rule = MatchRule::builder()
        .msg_type(zbus::message::Type::Signal)
        .interface("org.a11y.atspi.Event.Object")?
        .member("StateChanged")?
        .arg(0, "focused")?
        .build();
    let windows = MessageStream::for_match_rule(window_rule, &conn, Some(64)).await?;
    let focus = MessageStream::for_match_rule(focus_rule, &conn, Some(64)).await?;
    let mut messages = futures_util::stream::select(windows, focus);

    log::info!("dialogs: watching the accessibility bus for message dialogs");

    let names = TypeNames::load();
    // Dialogs already looked at, message boxes or not
    let mut announced: HashMap<Object, Instant> = HashMap::new();

    while let Some(msg) = messages.next().await {
        let Ok(msg) = msg else { continue };
        let header = msg.header();
        let (Some(sender), Some(path), Some(member)) =
            (header.sender(), header.path(), header.member())
        else {
            continue;
        };
        let source: Object = (sender.to_string(), path.to_owned().into());

        let object = match member.as_str() {
            "Create" | "Activate" => source,
            "Destroy" => {
                announced.remove(&source);
                continue;
            }
            "StateChanged" => {
                // Focus gained (the second field is 1), not lost
                let body = msg.body();
                let gained = body
                    .deserialize::<zbus::zvariant::Structure<'_>>()
                    .is_ok_and(|event| {
                        matches!(event.fields().get(1), Some(zbus::zvariant::Value::I32(1)))
                    });
                if !gained {
                    continue;
                }
                let found =
                    tokio::time::timeout(INSPECT_TIMEOUT, enclosing_dialog(&conn, &source)).await;
                match found {
                    Ok(Some(dialog)) => dialog,
                    _ => continue,
                }
            }
            _ => continue,
        };

        announced.retain(|_, at| at.elapsed() < ANNOUNCED_TTL);
        if announced.contains_key(&object) {
            continue;
        }

        let kind = tokio::time::timeout(INSPECT_TIMEOUT, classify(&conn, &object, &names, guess))
            .await
            .ok()
            .flatten();
        announced.insert(object, Instant::now());
        let Some(kind) = kind else { continue };

        log::info!("dialogs: {} opened", kind.sound_id());
        if tx
            .send(SoundEvent::Custom(kind.sound_id().into()))
            .await
            .is_err()
        {
            break;
        }
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn guess(texts: &[&str]) -> Kind {
        guess_kind(
            &texts.iter().map(|t| t.to_string()).collect::<Vec<_>>(),
            false,
        )
    }

    #[test]
    fn guesses_from_text() {
        assert_eq!(guess(&["Save changes before closing?"]), Kind::Question);
        assert_eq!(
            guess(&["Could not open the file", "Try again?"]),
            Kind::Error
        );
        assert_eq!(
            guess(&["Warning", "The disk is nearly full"]),
            Kind::Warning
        );
        assert_eq!(guess(&["Update installed"]), Kind::Message);
        assert_eq!(guess(&[]), Kind::Message);
        assert_eq!(
            guess(&["Delete it? This cannot be undone."]),
            Kind::Question
        );
        assert_eq!(
            guess(&["Is this a question? Closes by itself."]),
            Kind::Question
        );
        assert_eq!(
            guess_kind(&["Replace file".to_string()], true),
            Kind::Question
        );
    }

    #[test]
    fn gtk3_names_map_to_types() {
        let names = TypeNames::load();
        assert_eq!(names.kind("Error"), Some(Kind::Error));
        assert_eq!(names.kind("Question"), Some(Kind::Question));
        assert_eq!(names.kind("Preferences"), None);
        assert!(names.yes_no(&["Yes".to_string(), "No".to_string()]));
        assert!(!names.yes_no(&["OK".to_string()]));
    }
}
