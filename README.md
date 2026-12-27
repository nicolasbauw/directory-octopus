# Directory Octopus

A modern take on Amiga's Directory Opus 4: a retro-styled, dual-pane file
manager built in Rust with [egui](https://github.com/emilk/egui), featuring
a bitmap Topaz font and Workbench-style 3D bevels.

*(F1/F2/F3 switch between zoom levels.)*

## Features

- Two panes with independent navigation, copy/move/rename/delete, find, grep, hex viewer and a configurable button grid.
- Keyboard: ↑/↓ move the selection, Enter opens the folder or runs the file, Backspace goes up. Double-click does the same; `..` needs a double-click.
- **Get Sizes** computes the real size of the selected folders (or all folders of the active pane) in the background, shows them in the size column and totals the selection in the status bar. Symlinks are not followed.
- Custom buttons (right-click an empty grey slot) run a shell command in the background; its output opens in the viewer. Click `[CANCEL]` in the status bar to stop it.
- Browse CD images like folders: `.iso` (including raw 2352-byte images), `.bin`/`.cue` and `.img`, ISO 9660 with Joliet names. Nothing is extracted until you open a file.
- Double-click an archive (zip, rar, arj, 7z, lha, cab, tar...) to unpack it into a temporary folder and browse it; `..` returns to where it was.
- Extraction runs in the background with a progress bar and can be cancelled. Archives need `7z` (`unrar` / `arj` as fallbacks).
- **Image viewer** (red button, bottom right): the left pane keeps navigating while the right pane shows a thumbnail grid of the folder (or of the subfolder under the cursor), or the image under the cursor (png, jpg, gif, bmp, webp, tiff). Click a thumbnail to open it, click the image to go back, Esc or the Image viewer button again to leave.
- Running a file from an image extracts its folder to `/tmp` first. The **Clean Tmp** button deletes only what Directory Octopus put there.

## Building

```sh
cargo build --release
```

## Installing on Arch Linux

Two PKGBUILDs are provided in `packaging/`:

- `PKGBUILD` builds the latest tagged release.
- `PKGBUILD-git` builds directly from the latest commit on `master`.

```sh
cd packaging
makepkg -si -p PKGBUILD      # tagged release
# or
makepkg -si -p PKGBUILD-git  # git version
```

Either one installs the `directory-octopus` binary, its `.desktop` entry,
and its icon.

## License

Licensed under either of [MIT](LICENSE-MIT) or [Apache-2.0](LICENSE-APACHE)
at your option.
