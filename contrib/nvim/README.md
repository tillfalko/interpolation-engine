# Neovim syntax highlighting for `.ie`

A minimal hand-written Vim syntax file. No Tree-sitter, no plugin manager.

## Install (easiest, non-invasive)

Point Neovim's runtimepath at this directory — it has `syntax/` and `ftdetect/`
laid out the way Neovim expects, so both are picked up automatically. In your
`init.lua`:

```lua
vim.opt.runtimepath:append("/absolute/path/to/repo/contrib/nvim")
```

Then open any `.ie` file.

## Install (copy into your config)

```sh
mkdir -p ~/.config/nvim/syntax ~/.config/nvim/ftdetect
cp contrib/nvim/syntax/ie.vim   ~/.config/nvim/syntax/
cp contrib/nvim/ftdetect/ie.vim ~/.config/nvim/ftdetect/
```

## NixOS / home-manager

If `~/.config/nvim` is a read-only symlink into the store, use the runtimepath
method above (it points at a normal writable path), or wire the files in through
home-manager, e.g.:

```nix
xdg.configFile."nvim/syntax/ie.vim".source   = ./contrib/nvim/syntax/ie.vim;
xdg.configFile."nvim/ftdetect/ie.vim".source = ./contrib/nvim/ftdetect/ie.vim;
```
