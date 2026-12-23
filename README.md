# stsl

A simple, themeable screen locker forked from `spookylock` that runs inside **`kitty`** hosted by **`cage`** (with optional legacy `/dev/console` VT-locking mode via `--vt`).

## Design

`stsl` keeps `spookylock`'s modular two-binary architecture:

- **`stsl`**: Launcher binary. By default, switches to a new blank VT, sets `VT_LOCKSWITCH` (so `Ctrl+Alt+F*` and desktop compositor keybinds like Hyprland cannot bypass it), **drops privileges back to your normal user** (preserving supplementary groups like `video`/`render`/`input`/`seat`), unsets `WAYLAND_DISPLAY`/`DISPLAY`, and runs bare **`cage` + `kitty`** natively on the physical display. If `cage` fails to start on the VT (e.g. DRM/seat contention), it automatically falls back to running `stsl-interface` directly on the locked raw TTY so you're never stuck on a blank screen.
  - Only unlocks after `stsl-interface` both exits `0` and writes a private unlock marker created only on PAM success.
  - Pass `--no-cage` for an unisolated fullscreen `kitty` preview window inside your current session (no root required).
  - Pass `--tty` to skip `cage`/`kitty` and use the raw-TTY interface on the locked VT directly.
- **`stsl-interface`**: `cursive` TUI (using `TerminalDefault` colors and the `crossterm` backend) that authenticates the target user via PAM (on a background thread so the UI never freezes) and wraps **`kitten themes`** for live theme previewing and switching without modifying `~/.config/kitty/kitty.conf`.

## Runtime Dependencies

- `kitty` (includes `kitten`) — terminal renderer and theme provider
- `cage` — Wayland kiosk compositor (optional if using `--no-cage` or `--tty`)
- Linux-PAM (`libpam0g` / `pam`)

## Configuration

`stsl` reads `$XDG_CONFIG_HOME/stsl/config.toml` (falling back to `~/.config/stsl/config.toml`). Every field is optional; with no config file, `stsl` uses kitty's default color scheme and sensible defaults.

```toml
# Any theme name from `kitten themes`, a user theme in ~/.config/kitty/themes, or "Default"
theme = "Default"

[kitty]
use_cage = true
cage_args = ["-s"]
# kitty_args = ["--override", "background_opacity=0.9"]
# Value passed to `kitten themes --cache-age` (-1 = offline only)
cache_age = -1

[ui]
title = "Locked"
# "left", "center", or "right"
title_align = "center"
# Set to "" to omit the label (and spacing) before the username / input
username_prompt = "Username "
prompt = "Password "
show_username = false
input_width = 32
borders = true
# "simple", "outset", or "none"
border_style = "simple"
# "" hides input completely; default is "*" (or e.g. "•")
password_mask = "*"
show_theme_hint = false

[auth]
# Use "common-auth" or "login" on distros without /etc/pam.d/system-auth
pam_service = "system-auth"
error_message = "Authentication failed"
show_attempts = false
```

## Themes (`kitten themes`)

`stsl` discovers themes offline from:
1. `"Default"` (restores kitty's own default colors)
2. User `.conf` files in `$XDG_CONFIG_HOME/kitty/themes` (or `~/.config/kitty/themes`)
3. Kitty's local `themes.json` cache (if you have run `kitten themes` before)

To fetch or update the full 300+ theme list from `kovidgoyal/kitty-themes`, either run `stsl --refresh-themes` or press **Refresh** inside the theme picker.

### Keyboard Shortcuts

- **`Enter`**: Submit password to PAM
- **`Ctrl+U`**: Clear password field
- **`Ctrl+T`**: Cycle to the next theme
- **`Ctrl+P`**: Open the searchable **Theme Picker** dialog
  - `Ctrl+F`: Jump straight to the **Search** bar
  - `Enter` (in Search): Leave the search bar, preview the highlighted match, and focus the theme list
  - `Up`/`Down` or `j`/`k`: Live-preview the highlighted theme across the entire `kitty` window
  - Click **Filter** (`All` / `Dark` / `Light`) to narrow themes
  - **Apply** (or `Enter` on list): Apply theme immediately for this session
  - **Save Default**: Persist `theme = "..."` to `config.toml` (preserving comments)
  - **Refresh**: Update kitty's theme cache
  - **Cancel** / `Esc`: Revert to the previous theme

Status messages appear **underneath** the password box: authentication status persists, while theme notices (save/apply/refresh/cycle) automatically clear after 3 seconds.

## Building & Installation

### Option 1: Install script (Arch, Debian/Ubuntu, Fedora, openSUSE)

Installs `kitty`, `cage`, and PAM headers, builds `stsl`, and installs both binaries:

```sh
./install.sh                 # installs to /usr/local/bin + /usr/local/lib/stsl with setuid enabled
./install.sh --no-setuid     # skips setuid (use `sudo -n stsl` or `--no-cage`)
./install.sh --user          # installs to ~/.local/bin + ~/.local/lib/stsl (without setuid)
```

### Option 2: Arch Linux `PKGBUILD`

```sh
cd packaging/arch
makepkg -si
```

### Option 3: Manual build

Build dependency: `libpam0g-dev` (Debian/Ubuntu) or `pam` (Arch/Fedora). `libclang` / `bindgen` is **not** required.

```sh
cargo build --release
```

Run directly from `target/release/stsl` (it automatically finds the sibling `stsl-interface` binary), or install `stsl` on `$PATH` with `stsl-interface` in `<prefix>/lib/stsl/` (e.g. `/usr/local/lib/stsl/stsl-interface`).

## Enabling True Locking (for `hypridle` / keybinds)

True locking needs `/dev/console` access solely for VT switching and `VT_LOCKSWITCH`. Only the parent `stsl` process keeps `/dev/console` open; `cage`, `kitty`, and `stsl-interface` immediately drop back to your real user account.

Choose one:

- **`setuid` root on `stsl`** *(recommended — no `sudo` prompt ever)*:
  ```sh
  sudo chown root:root /usr/local/bin/stsl && sudo chmod 4755 /usr/local/bin/stsl
  ```
- **Or passwordless `sudoers` rule**:
  ```sh
  echo "$USER ALL=(root) NOPASSWD: /usr/local/bin/stsl" | sudo tee /etc/sudoers.d/stsl
  ```
  and invoke `sudo -n stsl`.

Then in `~/.config/hypr/hypridle.conf`:

```ini
general {
    lock_cmd = pidof stsl || stsl
}
```

### Flags & Troubleshooting

- **Unisolated preview (no root, no VT lock)**: `stsl --no-cage`
- **Raw TTY on locked VT (skip `cage`/`kitty`)**: `stsl --tty`
- **PAM service troubleshooting**: `stsl` passes your real user (resolved via `getuid()` / `SUDO_UID`) to `stsl-interface`. If your regular password fails, check the PAM status message — on Debian/Ubuntu use `pam_service = "common-auth"` (or `"login"`), and on Arch/CachyOS try `"login"` if `"system-auth"` fails for your user stack.

## License

This project is licensed under either of Apache License, Version 2.0 or MIT license at your option.