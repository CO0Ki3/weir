//! Where a query comes from, read from the comment that some libraries add:
//! `/*action='index',controller='users'*/` in the sqlcommenter format, or
//! `/*controller:users,action:index*/` as Rails wrote before.

/// Keys that name a place in the code, most exact first.
const PLACES: &[&str] = &[
    "source_location",
    "caller",
    "file",
    "filepath",
    "code.filepath",
];
const LINES: &[&str] = &["line", "lineno", "code.lineno"];

/// Keys that only show that a comment consists of tags.
const OTHERS: &[&str] = &[
    "action",
    "application",
    "controller",
    "db_driver",
    "framework",
    "job",
    "namespaced_controller",
    "route",
    "traceparent",
    "tracestate",
];

/// The tags of a comment, or `None` if it is an ordinary one.
fn tags(comment: &str) -> Option<Vec<(String, String)>> {
    let mut found = vec![];
    for pair in comment.trim().split(',') {
        let pair = pair.trim();
        let (key, value) = match pair.split_once("='") {
            Some((key, value)) => (key, decode(value.strip_suffix('\'')?)),
            None => {
                let (key, value) = pair.split_once(':')?;
                (key, value.to_string())
            }
        };
        found.push((decode(key.trim()), value));
    }
    let known = |k: &String| {
        [PLACES, LINES, OTHERS]
            .iter()
            .any(|l| l.contains(&k.as_str()))
    };
    found.iter().any(|(k, _)| known(k)).then_some(found)
}

pub fn is_tags(comment: &str) -> bool {
    tags(comment).is_some()
}

/// The place and the endpoint that a comment names.
pub fn origin(comment: &str) -> Option<String> {
    let tags = tags(comment)?;
    let get = |keys: &[&str]| {
        let mut values = keys
            .iter()
            .filter_map(|k| tags.iter().find(|(key, _)| key == k));
        values
            .next()
            .map(|(_, v)| v.clone())
            .filter(|v| !v.is_empty())
    };
    let place = get(PLACES).map(|p| match get(LINES) {
        Some(line) if !p.ends_with(&format!(":{line}")) => format!("{p}:{line}"),
        _ => p,
    });
    let controller = get(&["namespaced_controller", "controller"]);
    let endpoint = match (controller, get(&["action"])) {
        (Some(controller), Some(action)) => Some(format!("{controller}#{action}")),
        (controller, action) => get(&["route", "job"]).or(controller).or(action),
    };
    match (place, endpoint) {
        (Some(place), Some(endpoint)) => Some(format!("{place} ({endpoint})")),
        (place, endpoint) => place.or(endpoint),
    }
}

/// Undoes URL encoding. Text that is not encoded comes back as it is.
fn decode(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = vec![];
    let mut i = 0;
    while i < bytes.len() {
        let hex = bytes
            .get(i + 1..i + 3)
            .and_then(|h| std::str::from_utf8(h).ok());
        match hex
            .filter(|_| bytes[i] == b'%')
            .and_then(|h| u8::from_str_radix(h, 16).ok())
        {
            Some(byte) => {
                out.push(byte);
                i += 3;
            }
            None => {
                out.push(bytes[i]);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats() {
        for (comment, expected) in [
            (
                "source_location='app%2Fuser.rb%3A12'",
                Some("app/user.rb:12"),
            ),
            (
                "source_location:app/user.rb:12:in `find'",
                Some("app/user.rb:12:in `find'"),
            ),
            (
                "action='index',controller='users',traceparent='00-5b-01'",
                Some("users#index"),
            ),
            (
                "controller:users,action:show,file:a.rb,line:3",
                Some("a.rb:3 (users#show)"),
            ),
            ("db_driver='django',route='%5Eusers%2F'", Some("^users/")),
            ("application:Shop", None),
            ("name: recent_orders", None),
            ("select o from Order o where o.id = :id", None),
            ("50% off, really: yes", None),
        ] {
            assert_eq!(origin(comment).as_deref(), expected, "{comment}");
        }
        assert!(is_tags("application:Shop") && !is_tags("TODO: remove"));
    }
}
