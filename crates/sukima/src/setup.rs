//! Print or install integration snippets for Rex, Hammerspoon, and tmux.

use std::fs;
use std::path::PathBuf;

pub const REX_LUA: &str = include_str!("../../../integrations/rex/sukima.lua");
pub const HAMMERSPOON_LUA: &str = include_str!("../../../integrations/hammerspoon/sukima.lua");
pub const TMUX_CONF: &str = r#"# sukima tmux integration (~/.tmux.conf)
# Press Prefix + O to pick a GitHub PR / Linear Issue from the current pane
# and open it in a reusable right-hand split pane (requires fzf).
bind-key O run-shell -b '
  target=$(tmux capture-pane -p -J -S -200 | sukima extract --format plain | fzf-tmux -p 70%,50% --prompt="sukima> " | cut -f1)
  [ -n "$target" ] && sukima open "$target" --mux tmux
'
"#;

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
            "unknown integration `{other}`; expected rex, hammerspoon, or tmux"
        )),
    }
}
