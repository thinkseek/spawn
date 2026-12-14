use std::collections::BTreeMap;

pub(super) fn dir_of(path: &str) -> &str {
    path.rfind('/').map_or("", |at| &path[..at])
}

pub(super) fn join(dir: &str, rel: &str) -> String {
    if dir.is_empty() {
        rel.to_string()
    } else {
        format!("{dir}/{rel}")
    }
}

pub(super) fn normalize(path: &str) -> Option<String> {
    let mut parts = Vec::new();
    for part in path.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                parts.pop()?;
            }
            other => parts.push(other),
        }
    }
    Some(parts.join("/"))
}

pub(super) fn is_relative_spec(spec: &str) -> bool {
    spec == "." || spec == ".." || spec.starts_with("./") || spec.starts_with("../")
}

pub(super) fn nearest<'m, T>(
    map: &'m BTreeMap<String, T>,
    mut dir: &str,
) -> Option<(&'m str, &'m T)> {
    loop {
        if let Some((key, value)) = map.get_key_value(dir) {
            return Some((key.as_str(), value));
        }
        if dir.is_empty() {
            return None;
        }
        dir = dir_of(dir);
    }
}
