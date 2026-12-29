//! Building from the project's folder, as with SCons: `kaon target=editor tests=yes`. The build folder is found or set up
//! from what is on the command line, so that nobody has to name it, and nothing typed earlier is remembered.

use crate::util::*;
use crate::{State, generate, profile, versions};

/// Options and compilers of the person who builds, for all their builds of a project.
const PERSONAL: &str = "custom.ini";

/// Commands that work on a build folder.
const COMMANDS: &[&str] =
    &["compile", "test", "watch", "daemon", "clean", "configure", "introspect", "graph", "analyze", "doctor", "ide"];

pub enum Meaning {
    /// The command with its build folder.
    Run(Vec<String>),
    /// Nothing is left to do.
    Done,
    /// The arguments name a build folder themselves, or there is no project here.
    AsWritten,
}

fn is_build_folder(d: &str) -> bool {
    is_file(&join(d, "kaon-private/setup.json"))
        || crate::meson_compat::is_meson_build_dir(d)
        || crate::cmake_compat::is_cmake_build_dir(d)
}

/// The innermost folder from here upwards whose build file has a `project()`.
pub fn find_project() -> Option<String> {
    let is_call = |l: &str| {
        let t = l.trim_start();
        t.len() >= 8
            && t[..7].eq_ignore_ascii_case("project")
            && t[7..].trim_start().starts_with('(')
    };
    let mut dir = std::path::PathBuf::from(absolute("."));
    loop {
        let here = slashes(&dir.to_string_lossy());
        if build_file(&here).is_some_and(|f| read(&join(&here, f)).is_ok_and(|t| t.lines().any(is_call))) {
            return Some(here);
        }
        if !dir.pop() {
            return None;
        }
    }
}

/// `name=value`, which sets an option.
fn option(a: &str) -> Option<(&str, &str)> {
    let (k, v) = a.split_once('=')?;
    let ok = k.starts_with(|c: char| c.is_ascii_alphabetic())
        && k.chars().all(|c| c.is_ascii_alphanumeric() || "_-.:".contains(c));
    ok.then_some((k, v))
}

/// The name of the build folder: the profile and the options, so that each set of them keeps its own objects.
fn folder_name(profile: Option<&str>, options: &std::collections::BTreeMap<String, String>) -> String {
    let mut parts: Vec<String> = profile.map(|p| stem(&slashes(p)).to_string()).into_iter().collect();
    for (k, v) in options {
        let v = match v.to_ascii_lowercase().as_str() {
            "yes" | "on" | "true" => "yes",
            "no" | "off" | "false" => "no",
            _ => v,
        };
        parts.push(format!("{k}-{v}"));
    }
    if parts.is_empty() {
        return "default".into();
    }
    let full = parts.join(".");
    let safe: String =
        full.chars().map(|c| if c.is_ascii_alphanumeric() || "_-.+".contains(c) { c } else { '_' }).collect();
    // Long paths are a problem on Windows, where a folder can't end with a dot either.
    if safe == full && safe.len() <= 64 && !safe.ends_with('.') {
        return safe;
    }
    format!("{}-{}", safe.chars().take(48).collect::<String>(), &sha1(&full)[..8])
}

/// Sets the folder up, if that wasn't done yet with the same options and files.
fn set_up(build: &str, want: &State) -> Result<(), String> {
    let has_manifest = is_file(&join(build, "build.shuriken")) || is_file(&join(build, "build.ninja"));
    if has_manifest && State::load(build).is_ok_and(|have| have == *want) {
        return Ok(());
    }
    let new = !std::path::Path::new(build).exists();
    generate(want, build, false, true).inspect_err(|_| {
        // Mistyping an option shouldn't leave a folder behind.
        if new {
            let _ = std::fs::remove_dir_all(build);
            // Only works if it's empty.
            let _ = std::fs::remove_dir(join(build, ".."));
        }
    })
}

/// Finds out which build folder `args` are about, and sets it up if needed.
pub fn resolve(args: &[String]) -> Result<Meaning, String> {
    let named = args.first().filter(|a| COMMANDS.contains(&a.as_str()));
    let mut rest = args[usize::from(named.is_some())..].to_vec();
    let mut command = named.map_or("compile", |s| s.as_str());
    let rev = if command == "compile" || command == "test" { versions::take(&mut rest, "--rev")? } else { None };
    let own_folder = rest.iter().any(|a| a == "-C" || a.starts_with("-C="));
    if rev.is_some() && (own_folder || is_build_folder(".")) {
        return Err("--rev has build folders of its own: use it from the project's folder, without -C".into());
    }
    if own_folder {
        return Ok(Meaning::AsWritten);
    }
    // As with `scons -c`.
    if command == "compile" && rest.iter().any(|a| a == "-c" || a == "--clean") {
        rest.retain(|a| a != "-c" && a != "--clean");
        if rev.is_some() {
            return Err("--rev can't be cleaned: remove its folder in build/commits instead".into());
        }
        command = "clean";
    }
    let run = |build: String, rest: Vec<String>| {
        // `configure` takes the folder by itself.
        let folder = if command == "configure" { vec![build] } else { vec!["-C".to_string(), build] };
        Meaning::Run([command.to_string()].into_iter().chain(folder).chain(rest).collect())
    };
    if is_build_folder(".") {
        if let Some(o) = rest.iter().find(|a| option(a).is_some()) {
            return Err(format!("this build folder has its options already. To change them: kaon configure -D{o}"));
        }
        return Ok(run(absolute("."), rest));
    }
    // Most commands also take the folder without `-C`.
    if command != "compile" && command != "test" && rest.iter().any(|a| is_build_folder(a)) {
        return Ok(Meaning::AsWritten);
    }
    let Some(mut src) = find_project() else { return Ok(Meaning::AsWritten) };
    if command == "configure" && rest.iter().any(|a| a.starts_with("-D")) {
        return Err(format!(
            "which build folder? From the project's folder, options are given to each build (kaon name=value), or kept in {PERSONAL}"
        ));
    }

    let mut want = State { src: src.clone(), ..State::default() };
    let mut kept = Vec::new();
    let mut after_dash = false;
    for a in rest {
        if !after_dash && a == "--" {
            after_dash = true;
            kept.push(a);
            continue;
        }
        if !after_dash
            && let Some((k, v)) = option(&a)
        {
            match k {
                "profile" => want.profile = Some(v.to_string()),
                _ => drop(want.options.insert(k.into(), v.into())),
            }
            continue;
        }
        kept.push(a);
    }
    let personal = join(&src, PERSONAL);
    if is_file(&personal) {
        want.native.push(personal);
    }
    if let Some(rev) = rev {
        let commit = versions::check_out(&src, &rev)?;
        if command == "compile" {
            // Before the targets, which may come after `--`.
            let name = versions::take(&mut kept, "--save")?.unwrap_or(commit.short);
            kept.splice(0..0, ["--save".to_string(), versions::save_folder(&src, &name)]);
        }
        src = commit.src;
        want.src = src.clone();
    }
    if let Some(p) = &want.profile {
        want.layers = profile::layers(&src, p)?.iter().map(|l| l.name().to_string()).collect();
    }
    let build = join(&src, &format!("build/{}", folder_name(want.profile.as_deref(), &want.options)));
    if command != "clean" {
        set_up(&build, &want)?;
    } else if !is_build_folder(&build) {
        println!("Nothing to clean, as {build} doesn't exist.");
        return Ok(Meaning::Done);
    }
    Ok(run(build, kept))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn folder_names() {
        let name = |profile, options: &[(&str, &str)]| {
            folder_name(profile, &options.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect())
        };
        assert_eq!(name(None, &[]), "default");
        assert_eq!(name(Some("profiles/release.ini"), &[]), "release");
        assert_eq!(name(Some("release"), &[("tests", "TRUE"), ("arch", "arm64")]), "release.arch-arm64.tests-yes");
        assert_eq!(name(None, &[("a", "no")]), name(None, &[("a", "false")]));
        // What a folder can't be named still gives different ones.
        let (x, y) = (name(None, &[("args", "-DA=1 /x")]), name(None, &[("args", "-DA=1 :x")]));
        assert!(x != y && !x.contains(['/', '=', ' ', ':']), "{x} {y}");
        assert!(name(None, &[("long", &"x".repeat(300))]).len() < 64);
    }

    #[test]
    fn options() {
        assert_eq!(option("sub:name=a=b"), Some(("sub:name", "a=b")));
        for no in ["target", "--suite=x", "C:/a=b", "=x", "-j=4"] {
            assert_eq!(option(no), None, "{no}");
        }
    }
}
