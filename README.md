**English** | [日本語](README.ja.md)

# RAR/CBR Archive Handler

Lets WhiteCanvas handle RAR and CBR archives the same way as ZIP. The images and videos inside can be registered as individual items without extracting the archive.

## What it does

- Adds `.rar` and `.cbr` files to your library as archives
- Makes a cover thumbnail from the archive
- Lets you read the archive in the viewer without expanding it
- Virtually expands the archive: the images (`jpg` `jpeg` `png` `gif` `webp` `bmp` `tiff` `avif`) and videos (`mp4` `mov` `avi` `mkv` `webm`) inside become separate items

## How to use

- Right-click an archive and choose "Virtual expand..." to expand it.
- To expand archives automatically when they are added, turn on "Auto-expand archives" in the source settings.

## Good to know

- This extension includes executables (`plugin.exe` and `unrar.exe`) that run as separate processes. They run on Windows only.
- To read RAR files, it uses the official freeware UnRAR (`unrar.exe`) by Alexander Roshal. UnRAR is distributed under its own license, separate from this extension's `LICENSE`. See `bin/windows/unrar-license.txt`.
- Restart WhiteCanvas after installing it. Files with these extensions are recognized from the next launch. If RAR files already in a source don't appear, rescan the source.
- The "Virtual expand..." menu and automatic expansion come from the core ZIP/CBZ archive handler (`archive-zip`). Keep it enabled.
- Split archives (`<name>.part1.rar`, `<name>.part2.rar`, …) are read from the first volume through all volumes, whichever volume you open (if a later volume is missing, only what that volume holds is shown).
- Password-protected archives can't be read (entering a password is not supported). They are not treated as errors: the list shows "Password protected", and you can find them with `thumb:encrypted` in search.
- For truncated or damaged archives, the images that can be read are used for the cover and pages.
- The archive file itself is left unchanged.
- This extension is bundled with WhiteCanvas as part of the Archive Pack (`archive-pack`) and is installed on the first launch. If you removed it, install it again from Browse in the Extension panel.

## Source

Start with `manifest.json` and `native/src/main.rs`.
