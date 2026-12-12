use super::{verify_update_app_identity, ResultType};
use hbb_common::{anyhow::anyhow, bail, libc};
use std::{
    ffi::CString,
    fs,
    os::unix::{ffi::OsStrExt, fs::MetadataExt},
    path::Path,
    process::Command,
};

const CORE: &str = "liblibrustdesk.dylib";
const UI: &str = "App.framework/Versions/A/App";
const ENGINE: &str = "FlutterMacOS.framework/Versions/A/FlutterMacOS";

fn exchange(left: &Path, right: &Path) -> ResultType<()> {
    let left = CString::new(left.as_os_str().as_bytes())?;
    let right = CString::new(right.as_os_str().as_bytes())?;
    if unsafe { libc::renamex_np(left.as_ptr(), right.as_ptr(), libc::RENAME_SWAP) } != 0 {
        return Err(std::io::Error::last_os_error().into());
    }
    Ok(())
}

// The launcher's ad-hoc signature is frozen. Switch the two release binaries
// together in the user's installation, retaining the previous tree until the
// relaunch helper has been scheduled. Never elevate to write into a user's app.
pub(super) fn install(
    installed: &Path,
    candidate: &Path,
    is_idle: impl FnOnce() -> bool,
    relaunch: impl FnOnce() -> ResultType<()>,
) -> ResultType<()> {
    let uid = unsafe { libc::geteuid() };
    if uid == 0 || fs::symlink_metadata(installed)?.uid() != uid {
        bail!("Component updates require the user who owns this installation");
    }
    verify_update_app_identity(installed, candidate)?;
    let live = installed.join("Contents/Frameworks");
    let source = candidate.join("Contents/Frameworks");
    if !Command::new("/usr/bin/cmp")
        .arg("-s")
        .arg(live.join(ENGINE))
        .arg(source.join(ENGINE))
        .status()?
        .success()
    {
        bail!("This update requires a different Flutter engine");
    }
    // Assets and native registrations come from the installed runner. Fail
    // before switching if the AOT release expects a different asset bundle.
    let assets = "App.framework/Versions/A/Resources/flutter_assets";
    if !Command::new("/usr/bin/diff")
        .arg("-qr")
        .arg(live.join(assets))
        .arg(source.join(assets))
        .status()?
        .success()
    {
        bail!("This update requires different Flutter assets");
    }
    let scratch = tempfile::Builder::new()
        .prefix(".rustdesk-components-")
        .tempdir_in(
            installed
                .parent()
                .ok_or_else(|| anyhow!("Missing app directory"))?,
        )?;
    let staged = scratch.path().join("Frameworks");
    if !Command::new("/usr/bin/ditto")
        .arg(&live)
        .arg(&staged)
        .status()?
        .success()
    {
        bail!("Could not stage installed frameworks");
    }
    for name in [CORE, UI] {
        let dst = staged.join(name);
        if dst.canonicalize()? != staged.canonicalize()?.join(name)
            || !fs::symlink_metadata(&dst)?.is_file()
        {
            bail!("Unexpected installed component: {name}");
        }
        fs::remove_file(&dst)?;
        fs::copy(source.join(name), &dst)?;
        if !Command::new("/usr/bin/codesign")
            .args(["--verify", "--strict"])
            .arg(&dst)
            .status()?
            .success()
        {
            bail!("Invalid component signature: {name}");
        }
    }
    if !is_idle() {
        bail!("Active session or unavailable session status, deferring component update");
    }
    exchange(&live, &staged)?;
    if let Err(err) = relaunch() {
        if let Err(rollback) = exchange(&live, &staged) {
            let recovery = scratch.into_path();
            bail!(
                "{err}; component rollback failed ({rollback}); previous frameworks at {}",
                recovery.display()
            );
        }
        return Err(err);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[ignore = "requires installed and mounted Mac release bundles"]
    fn real_bundle_preserves_launcher_and_rolls_back() {
        let installed = std::env::var("RD_INSTALLED_APP").unwrap();
        let candidate = std::env::var("RD_MOUNTED_APP").unwrap();
        let candidate = Path::new(&candidate);
        let scratch = tempfile::tempdir().unwrap();
        let copy = scratch.path().join("RustDesk.app");
        assert!(Command::new("/usr/bin/ditto").arg(installed).arg(&copy).status().unwrap().success());
        let digest = |path| crate::update_hash::sha256_reader_hex(&mut fs::File::open(path).unwrap()).unwrap();
        let identity = || {
            let signature = Command::new("/usr/bin/codesign").args(["-d", "-r-", "-vvv"]).arg(&copy).output().unwrap();
            assert!(signature.status.success());
            let report = String::from_utf8(signature.stderr).unwrap();
            let hash = report.lines().find(|line| line.starts_with("CDHash=")).unwrap();
            let sealed = ["MacOS/RustDesk", "MacOS/service", "Info.plist", "_CodeSignature/CodeResources"]
                .map(|name| digest(copy.join("Contents").join(name)));
            (hash.to_owned(), sealed)
        };
        let pair = |app: &Path| [CORE, UI].map(|name| digest(app.join("Contents/Frameworks").join(name)));
        let baseline = identity();
        let previous = pair(&copy);
        let next = pair(candidate);
        assert_ne!(previous, next);
        let result = install(&copy, candidate, || true, || {
            assert_eq!(pair(&copy), next);
            bail!("simulated scheduling failure")
        });
        assert_eq!(result.unwrap_err().to_string(), "simulated scheduling failure");
        assert_eq!(pair(&copy), previous);
        assert_eq!(identity(), baseline);
        install(&copy, candidate, || true, || Ok(())).unwrap();
        assert_eq!(pair(&copy), next);
        assert_eq!(identity(), baseline);
        println!("{} before and after rollback and update, installed {next:?}", baseline.0);
    }

    #[test]
    fn component_pair_is_swapped_and_rolls_back_together() {
        let scratch = tempfile::tempdir().unwrap();
        let live = scratch.path().join("installed.app");
        let source = scratch.path().join("candidate.app");
        for (app, fixture) in [(&live, "/bin/echo"), (&source, "/bin/cat")] {
            let frameworks = app.join("Contents/Frameworks");
            for rel in [CORE, UI, ENGINE] {
                let path = frameworks.join(rel);
                fs::create_dir_all(path.parent().unwrap()).unwrap();
                fs::copy(if rel == ENGINE { "/bin/echo" } else { fixture }, path).unwrap();
            }
            fs::create_dir_all(
                frameworks.join("App.framework/Versions/A/Resources/flutter_assets"),
            )
            .unwrap();
            fs::write(app.join("Contents/Info.plist"), "<plist version=\"1.0\"><dict><key>CFBundleIdentifier</key><string>test.app</string></dict></plist>").unwrap();
        }
        let check_pair = |fixture| {
            let expected = fs::read(fixture).unwrap();
            for rel in [CORE, UI] {
                assert!(fs::read(live.join("Contents/Frameworks").join(rel)).unwrap() == expected);
            }
        };
        assert!(install(&live, &source, || false, || panic!("busy")).is_err());
        check_pair("/bin/echo");
        let result = install(
            &live,
            &source,
            || true,
            || {
                check_pair("/bin/cat");
                bail!("relaunch failed")
            },
        );
        assert_eq!(result.unwrap_err().to_string(), "relaunch failed");
        check_pair("/bin/echo");
        install(&live, &source, || true, || Ok(())).unwrap();
        check_pair("/bin/cat");
    }
}
