//! `spawn commit-map load <file> --source <git dir>` for post-rewrite commit mapping (objective 173).

use std::io::Write as _;
use std::process::Stdio;

use crate::Flags;

pub(crate) const USAGE: &str = "usage: spawn commit-map load <file> --source <git dir>";
const DROPPED: &str = "0000000000000000000000000000000000000000";

pub(crate) type Pair = (String, Option<String>);

pub(crate) fn command(rest: &[String]) -> Result<i32, String> {
    let (Some(verb), Some(file)) = (rest.first(), rest.get(1)) else {
        return Err(USAGE.to_string());
    };
    if verb != "load" || file.starts_with("--") {
        return Err(USAGE.to_string());
    }
    let flags = Flags::parse(&rest[2..])?;
    flags
        .reject_unknown(&["source"])
        .map_err(|e| format!("{e}\n{USAGE}"))?;
    let source = flags.required("source")?;
    let text =
        std::fs::read_to_string(file).map_err(|e| format!("read the commit map {file}: {e}"))?;
    let pairs = read(&text).map_err(|e| format!("the commit map {file}: {e}"))?;
    let missing = not_commits(&source, &pairs)?;
    if let Some(first) = missing.first() {
        return Err(format!(
            "{} new commit(s) of the map are not commits of {source} (the first: {first}): nothing loaded",
            missing.len()
        ));
    }
    let (count, loaded) = crate::open_store()?
        .commit_map_load(&pairs)
        .map_err(|e| e.to_string())?;
    if loaded {
        let dropped = pairs.iter().filter(|(_, new)| new.is_none()).count();
        println!("commit map: {count} pair(s) loaded ({dropped} dropped commit(s))");
    } else {
        println!("commit map: the same {count} pair(s) are loaded already; nothing changed");
    }
    Ok(0)
}

fn full(word: &str) -> bool {
    word.len() == 40 && word.bytes().all(|b| b.is_ascii_hexdigit())
}

pub(crate) fn read(text: &str) -> Result<Vec<Pair>, String> {
    let mut pairs = Vec::new();
    for (index, line) in text.lines().enumerate() {
        let number = index + 1;
        let fields: Vec<&str> = line.split_whitespace().collect();
        if fields.is_empty() || (index == 0 && fields == ["old", "new"]) {
            continue;
        }
        let [old, new] = fields[..] else {
            return Err(format!(
                "line {number} is not an `old new` pair: {:?}",
                line.chars().take(120).collect::<String>()
            ));
        };
        if !full(old) || !full(new) {
            return Err(format!(
                "line {number}: each commit is 40 hex characters: {:?}",
                line.chars().take(120).collect::<String>()
            ));
        }
        let new = new.to_ascii_lowercase();
        pairs.push((old.to_ascii_lowercase(), (new != DROPPED).then_some(new)));
    }
    if pairs.is_empty() {
        return Err("it holds no pair".to_string());
    }
    Ok(pairs)
}

fn not_commits(source: &str, pairs: &[Pair]) -> Result<Vec<String>, String> {
    let news: Vec<&str> = pairs.iter().filter_map(|(_, new)| new.as_deref()).collect();
    if news.is_empty() {
        return Ok(Vec::new());
    }
    let mut child = crate::sources::controller_git()
        .args([
            "--git-dir",
            source,
            "cat-file",
            "--batch-check=%(objecttype)",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("run git cat-file: {e}"))?;
    let mut input = news.join("\n");
    input.push('\n');
    let mut stdin = child.stdin.take().ok_or("git cat-file has no stdin")?;
    let writer = std::thread::spawn(move || stdin.write_all(input.as_bytes()));
    let output = child
        .wait_with_output()
        .map_err(|e| format!("run git cat-file: {e}"))?;
    let _ = writer.join();
    if !output.status.success() {
        return Err(format!(
            "git cat-file in {source}: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }
    let answers = String::from_utf8_lossy(&output.stdout);
    let answers: Vec<&str> = answers.lines().collect();
    if answers.len() != news.len() {
        return Err(format!(
            "git cat-file in {source} answered {} of {} commits",
            answers.len(),
            news.len()
        ));
    }
    Ok(news
        .iter()
        .zip(answers)
        .filter(|(_, a)| *a != "commit")
        .map(|(n, _)| (*n).to_string())
        .collect())
}

#[cfg(test)]
mod tests {
    use super::read;

    #[test]
    fn a_filter_repo_commit_map_is_read_as_pairs_and_its_dropped_commits_as_none() {
        let (a, b, c, zeros) = (
            "a".repeat(40),
            "B".repeat(40),
            "c".repeat(40),
            "0".repeat(40),
        );
        assert_eq!(
            read(&format!(
                "old                                      new\n{a} {b}\n\n{c} {zeros}\n"
            )),
            Ok(vec![(a.clone(), Some("b".repeat(40))), (c, None)])
        );
        assert_eq!(
            read(&format!("{a} {a}\n")),
            Ok(vec![(a.clone(), Some(a.clone()))])
        );
        assert!(
            read(&format!("old new\n{a} {b}\n{a}\n"))
                .unwrap_err()
                .contains("line 3")
        );
        assert!(read(&format!("{a} xyz\n")).unwrap_err().contains("line 1"));
        assert!(
            read(&format!("{a} {b}\nold new\n"))
                .unwrap_err()
                .contains("line 2")
        );
        assert!(read("old new\n").is_err());
    }
}
