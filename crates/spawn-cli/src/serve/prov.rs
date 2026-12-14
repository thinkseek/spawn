//! Read-only file provenance routes (`/api/prov/who`, `/change/<id>`, `/blast`).

use serde_json::Value;

use super::{BAD_REQUEST, open_store, parameter, percent_decoded};
use crate::provenance;

pub(super) fn who(query: &str) -> Result<Value, String> {
    let decoded = |name: &str| {
        parameter(query, name)
            .map(|text| {
                percent_decoded(text).ok_or_else(|| format!("{BAD_REQUEST}bad {name} {text}"))
            })
            .transpose()
    };
    if parameter(query, "line").is_some() {
        return Err(format!(
            "{BAD_REQUEST}a line's provenance needs the repository: spawn prov who <path>:<line>"
        ));
    }
    let path = decoded("path")?
        .filter(|path| !path.is_empty())
        .ok_or_else(|| format!("{BAD_REQUEST}?path= is required"))?;
    let domain = domain(decoded("source")?);
    let store = open_store()?;
    provenance::who_recorded(&store, domain.as_deref(), &path)
}

fn domain(source: Option<String>) -> Option<String> {
    source
        .filter(|source| !source.is_empty())
        .map(|source| provenance::index::domain_of(&source))
}

pub(super) fn change(id: &str) -> Result<Value, String> {
    let target = provenance::target(id).map_err(|error| format!("{BAD_REQUEST}{error}"))?;
    let store = open_store()?;
    provenance::show(&store, &target)
}

pub(super) fn blast(query: &str) -> Result<Value, String> {
    let text = parameter(query, "target")
        .filter(|text| !text.is_empty())
        .ok_or_else(|| format!("{BAD_REQUEST}?target= is required"))?;
    let word = percent_decoded(text).ok_or_else(|| format!("{BAD_REQUEST}bad target {text}"))?;
    let target = provenance::target(&word).map_err(|error| format!("{BAD_REQUEST}{error}"))?;
    let store = open_store()?;
    provenance::blast(&store, &target)
}

#[cfg(test)]
mod tests {
    use super::{BAD_REQUEST, blast, change, domain, who};

    #[test]
    fn a_bad_request_is_refused_before_the_store_is_opened() {
        for query in ["", "path=", "path=a.rs&line=3", "line=1"] {
            let error = who(query).expect_err(query);
            assert!(error.starts_with(BAD_REQUEST), "{query}: {error}");
        }
        for id in [
            "x",
            "abc",
            "c123",
            "12345678901234567890",
            "g".repeat(40).as_str(),
        ] {
            let error = change(id).expect_err(id);
            assert!(error.starts_with(BAD_REQUEST), "{id}: {error}");
        }
    }

    #[test]
    fn a_blast_without_a_valid_target_is_refused_before_the_store_is_opened() {
        for query in [
            "",
            "target=",
            "id=12",
            "target=abc",
            "target=%zz",
            "target=c123",
        ] {
            let error = blast(query).expect_err(query);
            assert!(error.starts_with(BAD_REQUEST), "{query}: {error}");
        }
    }

    #[test]
    fn an_empty_source_is_every_domain() {
        assert_eq!(domain(None), None);
        assert_eq!(domain(Some(String::new())), None);
        assert_eq!(
            domain(Some("/srv/a.git".to_string())),
            Some("git:/srv/a.git".to_string())
        );
    }
}
