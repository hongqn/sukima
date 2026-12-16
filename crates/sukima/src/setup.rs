//! Print or install integration snippets for Rex, macOS Opener, Hammerspoon, and tmux.

use std::fs;
use std::path::PathBuf;
#[cfg(target_os = "macos")]
use std::process::Command;

pub const REX_LUA: &str = include_str!("../../../integrations/rex/sukima.lua");
pub const HAMMERSPOON_LUA: &str = include_str!("../../../integrations/hammerspoon/sukima.lua");
pub const MACOS_OPENER_SWIFT: &str = include_str!("../../../integrations/macos/SukimaOpener.swift");
#[cfg(target_os = "macos")]
pub const MACOS_OPENER_PLIST: &str = include_str!("../../../integrations/macos/Info.plist");
pub const TMUX_CONF: &str = r##"# sukima tmux integration (~/.tmux.conf)
# Press Prefix + O to pick a GitHub PR / Linear Issue / Markdown file from the current pane
# and open it in a reusable right-hand split pane (requires fzf).
bind-key O run-shell -b '
  target=$(tmux capture-pane -p -J -S -200 | sukima extract --format plain --cwd "#{pane_current_path}" | fzf-tmux -p 70%,50% --prompt="sukima> " | cut -f1)
  [ -n "$target" ] && sukima open "$target" --mux tmux
'
"##;

pub fn run_setup(kind: &str, write: bool) -> Result<(), String> {
    let home = PathBuf::from(std::env::var("HOME").map_err(|_| "HOME is not set")?);
    let cfg_dir = home.join(".config/sukima");

    match kind {
        "rex" => {
            if write {
                fs::create_dir_all(&cfg_dir).map_err(|e| e.to_string())?;
                let dest = cfg_dir.join("rex.lua");
                fs::write(&dest, REX_LUA).map_err(|e| e.to_string())?;
                println!("Wrote {}", dest.display());
                println!("\nAdd these two lines to ~/.config/rex/init.lua:");
                println!(
                    "  local sukima = dofile(os.getenv(\"HOME\") .. \"/.config/sukima/rex.lua\")"
                );
                println!("  sukima.setup()");
            } else {
                print!("{REX_LUA}");
            }
            Ok(())
        }
        "macos-opener" => install_macos_opener(&home, write),
        "hammerspoon" => {
            if write {
                fs::create_dir_all(&cfg_dir).map_err(|e| e.to_string())?;
                let dest = cfg_dir.join("hammerspoon.lua");
                fs::write(&dest, HAMMERSPOON_LUA).map_err(|e| e.to_string())?;
                println!("Wrote {}", dest.display());
                println!("\nAdd these two lines to ~/.hammerspoon/init.lua:");
                println!(
                    "  local sukima = dofile(os.getenv(\"HOME\") .. \"/.config/sukima/hammerspoon.lua\")"
                );
                println!("  sukima.install()");
            } else {
                print!("{HAMMERSPOON_LUA}");
            }
            Ok(())
        }
        "tmux" => {
            print!("{TMUX_CONF}");
            Ok(())
        }
        other => Err(format!(
            "unknown integration `{other}`; expected rex, macos-opener, hammerspoon, or tmux"
        )),
    }
}

#[cfg(target_os = "macos")]
fn install_macos_opener(home: &std::path::Path, write: bool) -> Result<(), String> {
    if !write {
        print!("{MACOS_OPENER_SWIFT}");
        return Ok(());
    }
    let app_dir = home.join("Applications/SukimaOpener.app");
    let contents = app_dir.join("Contents");
    let macos_dir = contents.join("MacOS");
    fs::create_dir_all(&macos_dir).map_err(|e| e.to_string())?;
    fs::write(contents.join("Info.plist"), MACOS_OPENER_PLIST).map_err(|e| e.to_string())?;

    let tmp_swift = std::env::temp_dir().join(format!("SukimaOpener-{}.swift", std::process::id()));
    fs::write(&tmp_swift, MACOS_OPENER_SWIFT).map_err(|e| e.to_string())?;
    let bin_out = macos_dir.join("SukimaOpener");

    let compile = Command::new("/usr/bin/swiftc")
        .args(["-O", "-framework", "AppKit", "-o"])
        .arg(&bin_out)
        .arg(&tmp_swift)
        .output()
        .map_err(|e| format!("failed to run /usr/bin/swiftc (install Xcode CLT): {e}"))?;
    let _ = fs::remove_file(&tmp_swift);
    if !compile.status.success() {
        return Err(format!(
            "swiftc failed:\n{}",
            String::from_utf8_lossy(&compile.stderr)
        ));
    }

    let _ = Command::new("/usr/bin/codesign")
        .args(["--force", "--sign", "-"])
        .arg(&app_dir)
        .status();

    let lsregister = "/System/Library/Frameworks/CoreServices.framework/Frameworks/LaunchServices.framework/Support/lsregister";
    if std::path::Path::new(lsregister).is_file() {
        let _ = Command::new(lsregister).args(["-f"]).arg(&app_dir).status();
    }

    println!("Installed {}", app_dir.display());
    println!("\nNext steps:");
    println!("  1. Configure fallback apps in ~/.config/sukima/config.toml:");
    println!("       browser_bundle = \"com.google.Chrome\"");
    println!(
        "       markdown_app_bundle = \"com.apple.TextEdit\"  # or your Markdown app bundle ID"
    );
    println!(
        "  2. Set SukimaOpener as default web browser (System Settings -> Desktop & Dock -> Default web browser)"
    );
    println!(
        "     and/or default handler for .md files (Finder -> Get Info on any .md -> Open with -> Change All)."
    );
    Ok(())
}

#[cfg(not(target_os = "macos"))]
fn install_macos_opener(_home: &std::path::Path, write: bool) -> Result<(), String> {
    if !write {
        print!("{MACOS_OPENER_SWIFT}");
        Ok(())
    } else {
        Err("macos-opener is only supported on macOS".to_owned())
    }
}
