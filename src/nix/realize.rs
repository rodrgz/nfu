use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use crate::resolution::{BuildOutput, NixFailure, NixFailureKind};
use crate::shared::failure::{FailureKind, io_failure_kind};

use super::{NetworkCheckMode, check_command_output, format_command, run_process};

pub(super) fn build_target(
    cwd: &Path,
    installable: &str,
    temporary_out_link: &Path,
    build_command: Option<&[String]>,
    verbose: bool,
) -> Result<Vec<BuildOutput>, NixFailure> {
    let output_link = path_arg(temporary_out_link)?;
    let (bin, args) = target_invocation(build_command, installable, output_link, verbose);
    let output = run_process(cwd, &bin, &args, verbose)?;
    // The binary policy was checked before. Whether the pair builds is the
    // exit status, whatever the caches complained about.
    check_command_output(
        || format_command(&bin, &args),
        &output,
        None,
        NetworkCheckMode::OnFailureOnly,
    )?;
    read_output_links(temporary_out_link)
}

pub(super) fn realize_packages(
    cwd: &Path,
    installables: &[String],
    temporary_out_link: &Path,
    binary_only: bool,
    verbose: bool,
) -> Result<(), NixFailure> {
    let mut args = vec![
        "build",
        "--no-update-lock-file",
        "--out-link",
        path_arg(temporary_out_link)?,
    ];
    if binary_only {
        args.extend([
            "--max-jobs",
            "0",
            "--option",
            "builders",
            "",
            "--option",
            "fallback",
            "false",
        ]);
    }
    args.extend(installables.iter().map(String::as_str));
    let output = run_process(cwd, "nix", &args, verbose)?;
    check_command_output(
        || format_command("nix", &args),
        &output,
        None,
        NetworkCheckMode::OnFailureOnly,
    )?;
    read_output_links(temporary_out_link).map(|_| ())
}

pub(super) fn publish_output_links(
    cwd: &Path,
    absolute_out_link: &Path,
    outputs: &[BuildOutput],
) -> Result<Vec<String>, NixFailure> {
    let mut paths = Vec::with_capacity(outputs.len());
    for output in outputs {
        let mut path = absolute_out_link.as_os_str().to_owned();
        path.push(&output.link_suffix);
        let path = PathBuf::from(path);
        match fs::symlink_metadata(&path) {
            Ok(meta) if meta.is_symlink() => (),
            Ok(_) => {
                return Err(NixFailure::validation(
                    "publish Nix output link",
                    format!(
                        "output link '{}' is occupied by a non-symbolic-link file",
                        path.display()
                    ),
                ));
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => (),
            Err(error) => return Err(link_error("inspect output link", &path, &error)),
        }
        paths.push(path_arg(&path)?.to_owned());
    }

    for (index, (path, output)) in paths.iter().zip(outputs).enumerate() {
        // The temporary link keeps this output alive. Giving Nix the realized
        // path registers the checkout link without building the derivation again.
        let args = [
            "--realise",
            &output.store_path,
            "--add-root",
            path,
            "--indirect",
        ];
        let publication = run_process(cwd, "nix-store", &args, false).and_then(|result| {
            check_command_output(
                || format_command("nix-store", &args),
                &result,
                None,
                NetworkCheckMode::OnFailureOnly,
            )
        });
        if let Err(mut error) = publication {
            if index > 0 {
                let published = paths[..index].join(", ");
                error.summary = format!("{} (already published: {published})", error.summary);
            }
            return Err(error);
        }
    }
    Ok(paths)
}

fn read_output_links(temporary_out_link: &Path) -> Result<Vec<BuildOutput>, NixFailure> {
    let directory = temporary_out_link.parent().ok_or_else(|| {
        NixFailure::validation(
            "read Nix build outputs",
            format!(
                "temporary output link '{}' has no parent directory",
                temporary_out_link.display()
            ),
        )
    })?;
    let prefix = temporary_out_link
        .file_name()
        .ok_or_else(|| {
            NixFailure::validation(
                "read Nix build outputs",
                format!(
                    "temporary output link '{}' has no file name",
                    temporary_out_link.display()
                ),
            )
        })?
        .as_encoded_bytes();
    let entries = fs::read_dir(directory)
        .map_err(|e| link_error("list temporary output links", directory, &e))?;
    let mut outputs = Vec::new();
    for entry in entries {
        let entry =
            entry.map_err(|e| link_error("read temporary output link entry", directory, &e))?;
        let file_name = entry.file_name();
        let Some(suffix) = file_name.as_encoded_bytes().strip_prefix(prefix) else {
            continue;
        };
        if !suffix.is_empty() && !suffix.starts_with(b"-") {
            continue;
        }
        let path = entry.path();
        let target = fs::read_link(&path)
            .map_err(|e| link_error("read temporary output link", &path, &e))?;
        let suffix = std::str::from_utf8(suffix).map_err(|_| {
            NixFailure::validation(
                "read Nix build outputs",
                format!("invalid output name in '{}'", path.display()),
            )
        })?;
        if !target.is_absolute() {
            return Err(NixFailure::validation(
                "read Nix build outputs",
                format!(
                    "temporary output link '{}' does not point to an absolute store path",
                    path.display()
                ),
            ));
        }
        outputs.push(BuildOutput {
            store_path: path_arg(&target)?.to_owned(),
            link_suffix: suffix.into(),
        });
    }
    outputs.sort_unstable_by(|left, right| left.link_suffix.cmp(&right.link_suffix));
    if outputs.is_empty() {
        return Err(NixFailure::validation(
            "read Nix build outputs",
            format!(
                "the build runner did not create any output links at '{}'",
                temporary_out_link.display()
            ),
        ));
    }
    Ok(outputs)
}

fn path_arg(path: &Path) -> Result<&str, NixFailure> {
    path.to_str().ok_or_else(|| {
        NixFailure::validation(
            "pass path to Nix",
            format!("'{}' does not have a UTF-8 path", path.display()),
        )
    })
}

fn link_error(action: &'static str, path: &Path, error: &io::Error) -> NixFailure {
    let mut failure = NixFailure::validation(
        action,
        format!("failed to {action} '{}': {error}", path.display()),
    );
    if io_failure_kind(error) == FailureKind::Machine {
        failure.kind = NixFailureKind::Infrastructure;
    }
    failure
}

fn target_invocation(
    build_command: Option<&[String]>,
    installable: &str,
    output_link: &str,
    verbose: bool,
) -> (String, Vec<String>) {
    let standard_args = ["--no-update-lock-file", "--out-link", output_link];
    let Some((bin, template)) = build_command
        .and_then(<[String]>::split_first)
        .filter(|_| verbose)
    else {
        return (
            "nix".to_owned(),
            ["build"]
                .into_iter()
                .chain(standard_args)
                .chain([installable])
                .map(str::to_owned)
                .collect(),
        );
    };
    let mut args = Vec::new();
    let mut arguments = template.iter();
    let mut replaced = false;
    while let Some(arg) = arguments.next() {
        match arg.as_str() {
            "--" => {
                args.extend(standard_args.into_iter().map(str::to_owned));
                args.push(arg.clone());
                for remaining in arguments {
                    replaced |= remaining.contains("{target}");
                    args.push(remaining.replace("{target}", installable));
                }
                if !replaced {
                    args.push(installable.to_owned());
                }
                return (bin.clone(), args);
            }
            "--no-link" | "--no-update-lock-file" => (),
            "--out-link" | "-o" => {
                let _ = arguments.next();
            }
            arg if arg.starts_with("--out-link=") || arg.starts_with("-o") => (),
            _ => {
                replaced |= arg.contains("{target}");
                args.push(arg.replace("{target}", installable));
            }
        }
    }
    args.extend(standard_args.into_iter().map(str::to_owned));
    if !replaced {
        args.push(installable.to_owned());
    }
    (bin.clone(), args)
}

#[cfg(test)]
mod tests {
    use super::target_invocation;

    #[test]
    fn target_build_controls_all_output_link_forms() {
        for verbose in [false, true] {
            let command = [
                "nom",
                "-ofoo",
                "-o",
                "bar",
                "--out-link=baz",
                "--out-link",
                "qux",
            ]
            .map(String::from);
            let (_, args) = target_invocation(Some(&command), ".#host", "result", verbose);
            assert!(args.ends_with(
                &["--no-update-lock-file", "--out-link", "result", ".#host"].map(String::from)
            ));
            assert_eq!(args.len(), if verbose { 4 } else { 5 });
        }
    }
}
