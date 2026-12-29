//! Programs of other versions of a project, to compare with: `--rev` builds a commit without touching the checkout, and
//! `--save` keeps what was built where later builds don't replace it.

use crate::util::*;
use crate::{backend::git, introspect, paint, value_of};
use std::path::Path;

/// Takes `--name VALUE` out of the arguments. Those after `--` are targets.
pub fn take(args: &mut Vec<String>, name: &str) -> Result<Option<String>, String> {
    let end = args.iter().position(|a| a == "--").unwrap_or(args.len());
    let mut i = 0;
    while i < end {
        let start = i;
        if let Some(v) = value_of(&args[..end], &mut i, name)? {
            args.drain(start..=i);
            if v.is_empty() {
                return Err(format!("{name} needs a value"));
            }
            return Ok(Some(v));
        }
        i += 1;
    }
    Ok(None)
}

/// The folder that `--save` means: a name is one in `build/saved`, and anything else a path.
pub fn save_folder(src: &str, name: &str) -> String {
    if name.contains(['/', '\\']) || is_abs(name) || name == "." || name == ".." {
        return absolute(name);
    }
    join(src, &format!("build/saved/{name}"))
}

/// A folder in `build` that git doesn't see.
fn own_folder(src: &str, name: &str) -> Result<String, String> {
    let dir = join(src, &format!("build/{name}"));
    mkdir(&dir)?;
    write_if_changed(&join(&dir, ".gitignore"), "# Written by Kaon.\n*\n")?;
    Ok(dir)
}

/// A commit whose files are in a folder of their own.
pub struct Commit {
    /// Where the project is in there.
    pub src: String,
    pub short: String,
}

/// Writes the files of a commit to `build/commits`, unless they are there already.
pub fn check_out(src: &str, rev: &str) -> Result<Commit, String> {
    let ask = |args: &[&str]| git(src, args).map(|s| s.trim_end_matches(['\n', '\r']).to_string());
    let top = ask(&["rev-parse", "--show-toplevel"])?;
    let sub = ask(&["rev-parse", "--show-prefix"])?;
    let id = ask(&["rev-parse", "--verify", "--quiet", "--end-of-options", &format!("{rev}^{{commit}}")])
        .map_err(|_| format!("there is no commit `{rev}` here"))?;
    let short = id[..10.min(id.len())].to_string();
    println!("Commit: {}", ask(&["log", "-1", "--format=%h %s", &id])?);

    let all = own_folder(src, "commits")?;
    let to = join(&all, &short);
    // Written last, so that files are not taken for complete after an interruption.
    let done = format!("{to}.done");
    if !is_file(&done) || !is_dir(&to) {
        if Path::new(&to).exists() {
            std::fs::remove_dir_all(&to).map_err(|e| format!("can't remove {to}: {e}"))?;
        }
        export(&slashes(&top), &id, &to, &format!("{to}.index"))?;
        forget_listings();
    }
    let there = normalize(&join(&to, &sub));
    if build_file(&there).is_none() {
        return Err(format!(
            "{rev} has no kaon.build, meson.build, or CMakeLists.txt in {}",
            if sub.is_empty() { "its top folder" } else { &sub }
        ));
    }
    if !is_file(&done) {
        copy_subprojects(src, &there)?;
        write_if_changed(&done, &format!("{id}\n"))?;
    }
    // Options are those of today, so that only the code differs. Older commits may not have the profile yet.
    for e in std::fs::read_dir(join(src, "profiles")).into_iter().flatten().flatten() {
        let name = e.file_name().to_string_lossy().into_owned();
        if name.ends_with(".ini") {
            mkdir(&join(&there, "profiles"))?;
            write_if_changed(&join(&there, &format!("profiles/{name}")), &read(&slashes(&e.path().to_string_lossy()))?)?;
        }
    }
    forget_listings();
    Ok(Commit { src: there, short })
}

/// Writes all files of a commit, and of its submodules, with an index of its own: that of the user stays as it is.
fn export(repo: &str, id: &str, to: &str, index: &str) -> Result<(), String> {
    mkdir(to)?;
    let _ = std::fs::remove_file(index);
    let git_dir = git(repo, &["rev-parse", "--absolute-git-dir"])?;
    let env = [("GIT_DIR", git_dir.trim_end()), ("GIT_WORK_TREE", to), ("GIT_INDEX_FILE", index)]
        .map(|(k, v)| (k.to_string(), v.to_string()));
    let ask = |args: &[&str]| -> Result<String, String> {
        let cmd: Vec<String> = ["git", "-c", "core.longpaths=true"].iter().chain(args).map(|s| s.to_string()).collect();
        let o = run(&cmd, to, &env, None)?;
        if o.code != 0 {
            return Err(format!("can't get the files of {id} from {repo}: {}", o.err.trim()));
        }
        Ok(o.out)
    };
    ask(&["read-tree", id])?;
    ask(&["checkout-index", "--all", "--force"])?;
    let files = ask(&["ls-files", "--stage", "-z"])?;
    let _ = std::fs::remove_file(index);
    for f in files.split('\0') {
        let Some((info, path)) = f.split_once('\t') else { continue };
        let Some(info) = info.strip_prefix("160000 ") else { continue };
        let module = join(repo, path);
        if !Path::new(&join(&module, ".git")).exists() {
            println!("{} the submodule {path} isn't checked out, and is left out", paint("WARNING:", 33));
            continue;
        }
        export(&module, info.split(' ').next().unwrap_or_default(), &join(to, path), index)?;
    }
    Ok(())
}

/// Subprojects that were downloaded are not in the commit.
fn copy_subprojects(src: &str, there: &str) -> Result<(), String> {
    for e in std::fs::read_dir(join(src, "subprojects")).into_iter().flatten().flatten() {
        let name = e.file_name().to_string_lossy().into_owned();
        let (from, to) = (join(src, &format!("subprojects/{name}")), join(there, &format!("subprojects/{name}")));
        if build_file(&from).is_some() && build_file(&to).is_none() {
            println!("The subproject {name} isn't in the commit: using it as it is now");
            copy_folder(Path::new(&from), Path::new(&to)).map_err(|e| format!("can't copy {from}: {e}"))?;
        }
    }
    Ok(())
}

fn copy_folder(from: &Path, to: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(to)?;
    for e in std::fs::read_dir(from)? {
        let e = e?;
        let target = to.join(e.file_name());
        if e.file_name() == ".git" {
            continue;
        }
        if e.path().is_dir() {
            copy_folder(&e.path(), &target)?;
        } else {
            std::fs::copy(e.path(), target)?;
        }
    }
    Ok(())
}

/// Copies the programs and shared libraries of a build folder: all that are built by default, or only the programs in
/// `targets`. They keep their places, as programs look for their libraries relative to themselves.
pub fn save(build: &str, to: &str, targets: &[String]) -> Result<(), String> {
    let meta = introspect::load_introspect(build)?;
    let targets: Vec<String> = targets.iter().map(|t| normalize(&slashes(t))).collect();
    let all = targets.is_empty() || targets.iter().any(|t| t == "all");
    let (mut programs, mut libraries) = (Vec::new(), Vec::new());
    for t in meta["targets"].as_array().into_iter().flatten() {
        let s = |k: &str| t[k].as_str().unwrap_or_default().to_string();
        let id = s("id");
        let named = targets.iter().any(|wanted| introspect::is_named(t, wanted));
        match s("type").as_str() {
            "executable" if named || all && t["build_by_default"] == true => programs.push(id),
            // Any of them may be needed by the programs.
            "shared library" | "shared module" if Path::new(&join(build, &id)).is_file() => libraries.push(id),
            _ => {}
        }
    }
    if programs.is_empty() && (!all || libraries.is_empty()) {
        return Err("--save: no programs were built".into());
    }
    if let Some(src) = dirname(to).strip_suffix("/build/saved") {
        own_folder(src, "saved")?;
    }
    mkdir(to)?;
    let real = |p: &str| std::fs::canonicalize(p).ok();
    if real(to) == real(build) {
        return Err("--save: that is the build folder itself".into());
    }
    let copy = |from: &str, name: &str| -> Result<(), String> {
        let target = join(to, name);
        mkdir(dirname(&target))?;
        std::fs::copy(join(build, from), &target).map(drop).map_err(|e| format!("can't save {target}: {e}"))
    };
    for f in programs.iter().chain(&libraries) {
        copy(f, f)?;
    }
    if WINDOWS {
        // There, programs only find libraries next to them.
        for l in &libraries {
            for p in &programs {
                let beside = join(dirname(p), basename(l));
                if beside != *l {
                    copy(l, &beside)?;
                }
            }
        }
    }
    println!("{} {to}", paint("Saved in", 1));
    for p in &programs {
        println!("  {p}");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn arguments() {
        let list = |a: &[&str]| a.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        let mut args = list(&["-j", "2", "--rev", "HEAD~1", "app", "--save=x"]);
        assert_eq!(take(&mut args, "--rev"), Ok(Some("HEAD~1".into())));
        assert_eq!(take(&mut args, "--save"), Ok(Some("x".into())));
        assert_eq!(args, list(&["-j", "2", "app"]));
        assert_eq!(take(&mut args, "--rev"), Ok(None));
        assert!(take(&mut list(&["--rev"]), "--rev").is_err());
        assert_eq!(take(&mut list(&["--", "--rev", "x"]), "--rev"), Ok(None));
    }

    #[test]
    fn folders() {
        assert_eq!(save_folder("/p", "before"), "/p/build/saved/before");
        assert_eq!(save_folder("/p", "./before"), absolute("before"));
    }
}
