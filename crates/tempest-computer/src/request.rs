//! What an agent may ask, and the driver's call each becomes.

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

use crate::keys;

/// The most that is typed at once.
const MAX_TEXT: usize = 4000;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Direction {
    Up,
    Down,
    Left,
    Right,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Button {
    Left,
    Right,
    Middle,
}

/// One tool call. `app` is always a bundle identifier, and a process is
/// never named: Tempest finds it.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case", tag = "do", deny_unknown_fields)]
pub enum Request {
    /// The approved apps, and whether Tempest has what it needs.
    Apps {},
    /// Ask the user to approve an app, and wait for the answer.
    RequestApp {
        app: String,
    },
    /// Start an app, behind the others.
    Open {
        app: String,
    },
    Windows {
        app: String,
    },
    /// A window's elements, and a picture of it.
    Read {
        app: String,
        window: u64,
        find: Option<String>,
        picture: bool,
    },
    Click {
        app: String,
        window: u64,
        element: Option<String>,
        x: Option<f64>,
        y: Option<f64>,
        button: Option<Button>,
        count: Option<u8>,
    },
    Type {
        app: String,
        window: u64,
        element: Option<String>,
        x: Option<f64>,
        y: Option<f64>,
        text: String,
    },
    Press {
        app: String,
        window: u64,
        element: Option<String>,
        key: String,
        #[serde(default)]
        modifiers: Vec<String>,
    },
    Scroll {
        app: String,
        window: u64,
        element: Option<String>,
        direction: Direction,
        amount: Option<u8>,
    },
}

/// What goes over the socket: a request, and whose it is.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Call {
    pub request: Request,
    /// `TEMPEST_BROWSER_TOKEN`, which Tempest gives each terminal. Only for
    /// telling the user who it is: nothing is allowed because of it.
    pub token: Option<String>,
}

impl Request {
    pub fn app(&self) -> Option<&str> {
        match self {
            Request::Apps {} => None,
            Request::RequestApp { app }
            | Request::Open { app }
            | Request::Windows { app }
            | Request::Read { app, .. }
            | Request::Click { app, .. }
            | Request::Type { app, .. }
            | Request::Press { app, .. }
            | Request::Scroll { app, .. } => Some(app),
        }
    }

    /// The window and element it acts on.
    pub(crate) fn element(&self) -> Option<(u64, &str)> {
        match self {
            Request::Click { window, element, .. }
            | Request::Type { window, element, .. }
            | Request::Press { window, element, .. }
            | Request::Scroll { window, element, .. } => Some((*window, element.as_deref()?)),
            Request::Apps {}
            | Request::RequestApp { .. }
            | Request::Open { .. }
            | Request::Windows { .. }
            | Request::Read { .. } => None,
        }
    }

    /// The driver's tool and arguments for this, on process `pid`. `None`
    /// for what Tempest answers itself.
    ///
    /// Every argument is written here. The driver has others which must not
    /// be reachable: `delivery_mode` and `scope`, for two, take the user's
    /// own pointer and focus.
    pub(crate) fn driver_call(&self, pid: i32) -> Result<Option<(&'static str, Value)>, String> {
        let mut args = Map::new();
        args.insert("pid".into(), pid.into());
        let mut put = |name: &str, value: Value| {
            if !value.is_null() {
                args.insert(name.into(), value);
            }
        };
        let tool = match self {
            Request::Apps {} | Request::RequestApp { .. } | Request::Open { .. } => {
                return Ok(None);
            }
            Request::Windows { .. } => "list_windows",
            // `find` is not the driver's to do: it would find menus.
            Request::Read { window, picture, .. } => {
                put("window_id", json!(window));
                put("include_screenshot", json!(picture));
                "get_window_state"
            }
            Request::Click { window, element, x, y, button, count, .. } => {
                match (element, x, y) {
                    (Some(_), None, None) | (None, Some(_), Some(_)) => {}
                    _ => return Err("Give either 'element', or both 'x' and 'y'".into()),
                }
                put("window_id", json!(window));
                put("element_token", token(element)?);
                put("x", json!(x));
                put("y", json!(y));
                put("button", json!(button));
                put("count", json!(count.map(|count| count.clamp(1, 3))));
                "click"
            }
            Request::Type { window, element, x, y, text, .. } => {
                match (element, x, y) {
                    (_, None, None) | (None, Some(_), Some(_)) => {}
                    _ => return Err("Give 'element', both 'x' and 'y', or none of them".into()),
                }
                if text.chars().count() > MAX_TEXT {
                    return Err(format!("At most {MAX_TEXT} characters can be typed at once"));
                }
                put("window_id", json!(window));
                put("element_token", token(element)?);
                put("x", json!(x));
                put("y", json!(y));
                put("text", json!(text));
                "type_text"
            }
            Request::Press { window, element, key, modifiers, .. } => {
                keys::allowed(key, modifiers)?;
                put("window_id", json!(window));
                put("element_token", token(element)?);
                put("key", json!(key));
                if !modifiers.is_empty() {
                    put("modifiers", json!(modifiers));
                }
                "press_key"
            }
            Request::Scroll { window, element, direction, amount, .. } => {
                put("window_id", json!(window));
                put("element_token", token(element)?);
                put("direction", json!(direction));
                put("amount", json!(amount));
                "scroll"
            }
        };
        Ok(Some((tool, Value::Object(args))))
    }
}

/// An element as a read named it: `s0000002a:11`.
fn token(element: &Option<String>) -> Result<Value, String> {
    let Some(element) = element else { return Ok(Value::Null) };
    let good = element.strip_prefix('s').and_then(|rest| rest.split_once(':')).is_some_and(
        |(snapshot, row)| {
            snapshot.len() == 8
                && snapshot.bytes().all(|b| b.is_ascii_hexdigit())
                && !row.is_empty()
                && row.bytes().all(|b| b.is_ascii_digit())
        },
    );
    if good { Ok(json!(element)) } else { Err(format!("'{element}' is not an element")) }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn asked(value: Value) -> Result<Request, serde_json::Error> {
        serde_json::from_value(value)
    }

    #[test]
    fn becomes_the_drivers_call_on_tempests_process() {
        let click = json!({ "do": "click", "app": "a.b", "window": 7, "element": "s0000002a:11" });
        assert_eq!(
            asked(click).unwrap().driver_call(42).unwrap(),
            Some(("click", json!({ "pid": 42, "window_id": 7, "element_token": "s0000002a:11" })))
        );
        let read = json!({ "do": "read", "app": "a.b", "window": 7, "picture": false });
        assert_eq!(
            asked(read).unwrap().driver_call(42).unwrap(),
            Some((
                "get_window_state",
                json!({ "pid": 42, "window_id": 7, "include_screenshot": false })
            ))
        );
    }

    #[test]
    fn the_drivers_other_arguments_are_out_of_reach() {
        for (name, value) in [
            ("debug_image_out", json!("/tmp/x")),
            ("delivery_mode", json!("foreground")),
            ("scope", json!("desktop")),
            ("pid", json!(1)),
        ] {
            let mut click = json!({ "do": "click", "app": "a.b", "window": 7, "x": 1, "y": 1 });
            click[name] = value;
            assert!(asked(click).is_err(), "{name}");
        }
        assert!(asked(json!({ "do": "kill_app", "app": "a.b" })).is_err());
    }

    #[test]
    fn a_click_needs_one_place_to_click() {
        for place in [
            json!({}),
            json!({ "x": 1 }),
            json!({ "x": 1, "y": 1, "element": "s0000002a:11" }),
            json!({ "element": "11" }),
        ] {
            let mut click = json!({ "do": "click", "app": "a.b", "window": 7 });
            click.as_object_mut().unwrap().extend(place.as_object().unwrap().clone());
            assert!(asked(click).unwrap().driver_call(1).is_err(), "{place}");
        }
    }
}
