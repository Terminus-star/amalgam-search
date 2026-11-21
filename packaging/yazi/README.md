# Amalgam Search for Yazi

`amalgam.yazi` searches the folder Yazi shows with Amalgam Search's index and
reveals the file you pick. It opens `fm-fzf` (an fzf picker over `ams`), so
both need to be on `PATH`.

Install, from the repository root:

```sh
install -D -m 644 packaging/yazi/amalgam.yazi/main.lua ~/.config/yazi/plugins/amalgam.yazi/main.lua
install -m 755 scripts/fm-fzf ~/.local/bin/fm-fzf
```

Then bind a key in `~/.config/yazi/keymap.toml`, for example in place of
Yazi's own name search (`fd`) on `s`:

```toml
[[mgr.prepend_keymap]]
on   = "s"
run  = "plugin amalgam"
desc = "Search here with Amalgam Search"
```

Differences from Yazi's `s`: results come from the index (instant, Everything
syntax and `fuzzy:`), are shown in fzf rather than as a Yazi search folder, and
include only what the index holds (excluded folders and file types are absent).
