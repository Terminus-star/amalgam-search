//! MIME types by file name, from the system's freedesktop shared-mime-info
//! glob list (`/usr/share/mime/globs2`), so types match what KDE and GNOME
//! apps show. Only the name is used, never the file's contents. Globs other
//! than `*.ext` and exact names (a few dozen) are not supported.
use std::collections::HashMap;
use std::sync::OnceLock;

#[derive(Default)]
struct Globs {
    /// Lower-case extension (`tar.gz`) -> (weight, type), for case-blind rules.
    ext: HashMap<Vec<u8>, (u32, String)>,
    /// Extensions whose rule is case-sensitive (`:cs`), as written.
    ext_cs: HashMap<Vec<u8>, (u32, String)>,
    /// Exact names (`Makefile`), as written.
    names: HashMap<Vec<u8>, (u32, String)>,
}

fn keep(map: &mut HashMap<Vec<u8>, (u32, String)>, key: &[u8], weight: u32, mime: &str) {
    let slot = map.entry(key.to_vec()).or_insert((0, String::new()));
    if weight > slot.0 {
        *slot = (weight, mime.to_owned());
    }
}

fn parse(text: &str) -> Globs {
    let mut globs = Globs::default();
    for line in text.lines().filter(|l| !l.starts_with('#')) {
        // weight:type:glob[:flags]
        let mut parts = line.splitn(4, ':');
        let (Some(weight), Some(mime), Some(glob)) = (parts.next(), parts.next(), parts.next())
        else {
            continue;
        };
        let Ok(weight) = weight.parse::<u32>() else {
            continue;
        };
        let case = parts
            .next()
            .is_some_and(|flags| flags.split(',').any(|f| f == "cs"));
        let wild = |s: &str| s.contains(['*', '?', '[']);
        match glob.strip_prefix("*.") {
            Some(ext) if !wild(ext) && case => {
                keep(&mut globs.ext_cs, ext.as_bytes(), weight, mime)
            }
            Some(ext) if !wild(ext) => {
                keep(
                    &mut globs.ext,
                    ext.to_ascii_lowercase().as_bytes(),
                    weight,
                    mime,
                );
            }
            None if !wild(glob) => keep(&mut globs.names, glob.as_bytes(), weight, mime),
            _ => {}
        }
    }
    globs
}

fn globs() -> &'static Globs {
    static GLOBS: OnceLock<Globs> = OnceLock::new();
    GLOBS.get_or_init(|| {
        std::fs::read_to_string("/usr/share/mime/globs2")
            .map(|text| parse(&text))
            .unwrap_or_default()
    })
}

/// The MIME type of a file called `name`, or None when no rule matches.
pub fn by_name(name: &[u8]) -> Option<&'static str> {
    lookup(globs(), name)
}

fn lookup<'g>(globs: &'g Globs, name: &[u8]) -> Option<&'g str> {
    if let Some((_, mime)) = globs.names.get(name) {
        return Some(mime);
    }
    // Longest extension first: `a.tar.gz` is a tar.gz before it is a gz.
    for (at, _) in name
        .iter()
        .enumerate()
        .filter(|(i, b)| **b == b'.' && *i > 0)
    {
        let ext = &name[at + 1..];
        if let Some((_, mime)) = globs.ext_cs.get(ext) {
            return Some(mime);
        }
        if let Some((_, mime)) = globs.ext.get(&ext.to_ascii_lowercase()) {
            return Some(mime);
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_and_longest_extensions_win() {
        let globs = parse(
            "# comment\n\
             50:application/gzip:*.gz\n\
             50:application/x-compressed-tar:*.tar.gz\n\
             50:text/x-makefile:Makefile\n\
             50:text/x-c:*.c\n\
             50:text/x-c++src:*.C:cs\n\
             60:text/markdown:*.md\n\
             40:text/plain:*.md\n\
             50:image/x-foo:*.[ab]x\n",
        );
        let get = |n: &str| lookup(&globs, n.as_bytes());
        assert_eq!(get("a.tar.gz"), Some("application/x-compressed-tar"));
        assert_eq!(get("a.GZ"), Some("application/gzip"));
        assert_eq!(get("Makefile"), Some("text/x-makefile"));
        assert_eq!(get("main.c"), Some("text/x-c"));
        assert_eq!(get("main.C"), Some("text/x-c++src"));
        assert_eq!(get("notes.md"), Some("text/markdown"));
        assert_eq!(get(".hidden"), None);
        assert_eq!(get("thing.ax"), None);
    }
}
