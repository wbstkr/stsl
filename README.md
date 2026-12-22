# stsl

A simple, themeable screen locker forked from `spookylock` that runs inside **`kitty`** hosted by **`cage`** (with optional legacy `/dev/console` VT-locking mode via `--vt`).

## Design

`stsl` keeps `spookylock`'s modular two-binary architecture:

- **`stsl`**: Launcher binary. By default, launches `kitty` fullscreen inside `cage` with a private `0700` Unix remote-control socket restricted strictly to `set-colors`. Also supports `--no-cage` (direct `kitty` launch for testing/WM rules) and `--vt` (original `/dev/console` + `VT_LOCKSWITCH` TTY lock mode).
- **`stsl-interface`**: `cursive` TUI (using `TerminalDefault` colors and the `crossterm` backend) that authenticates the target user via PAM and wraps **`kitten themes`** for live theme previewing and switching without modifying `~/.config/kitty/kitty.conf`.

## Runtime Dependencies

- `kitty` (includes `kitten`) — terminal renderer and theme provider
- `cage` — Wayland kiosk compositor (optional if using `--no-cage` or `--vt`)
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
prompt = "Password"
show_username = false
input_width = 32
borders = true
shadow = false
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
  - `Enter` (in Search): Leave the search bar and focus the theme list
  - `Up`/`Down` or `j`/`k`: Live-preview the highlighted theme across the entire `kitty` window
  - Click **Filter** (`All` / `Dark` / `Light`) to narrow themes
  - **Apply**: Use theme for this session
  - **Save Default**: Persist `theme = "..."` to `config.toml` (preserving comments)
  - **Refresh**: Update kitty's theme cache
  - **Cancel** / `Esc`: Revert to the previous theme

Status messages appear **underneath** the password box: authentication status persists, while theme notices (save/apply/refresh/cycle) automatically clear after 3 seconds.

## Building & Installation

### Option 1: Install script (Arch, Debian/Ubuntu, Fedora, openSUSE)

Installs `kitty`, `cage`, and PAM headers, builds `stsl`, and installs both binaries:

```sh
./install.sh          # installs to /usr/local/bin
./install.sh --user   # installs to ~/.local/bin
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

Run directly from `target/release/stsl` (it automatically finds the sibling `stsl-interface` binary), or copy both `target/release/stsl` and `target/release/stsl-interface` to somewhere on `$PATH`.

- **Default (`cage` + `kitty`)**: No root or `setuid` required.
- **Direct `kitty` (no kiosk isolation)**: `stsl --no-cage`
- **Legacy VT lock mode (`--vt`)**: Requires effective root privileges (`sudo` or `chmod +s /path/to/stsl`) to access `/dev/console`. Note that `Save Default` refuses to write `config.toml` while running as root for a non-root user.
- **PAM service troubleshooting**: `stsl` passes your `$USER` environment variable to `stsl-interface --user $USER`. If your regular password fails, check the PAM status message — on Debian/Ubuntu use `pam_service = "common-auth"` (or `"login"`), and on Arch/CachyOS try `"login"` if `"system-auth"` fails for your user stack.

## License

This project is licensed under either of Apache License, Version 2.0 or MIT license at your option.