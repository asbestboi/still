<p align="center"><img src="assets/icon-256.png" width="128" alt="Still: a polished steel ball with an S carved into it"></p>

# Still

A quiet photo editor for Linux, Windows and macOS, written in Rust (egui).
Still edits tone, colour and film texture, and adds a few restrained glitches.

![Presets: the Overcast preset on a misty valley](assets/screenshots/presets.jpg)

| | |
|---|---|
| ![Adjust: light and colour sliders on a canal photo](assets/screenshots/adjust.jpg) | ![Glitch: vertical pixel sort on a city at dusk](assets/screenshots/glitch.jpg) |
| **Adjust**: light, colour and detail, for the whole photo or a mask | **Glitch**: pixel sort, data streaks, slice shift, RGB split |

![Photos: a folder of photos with marks and a filmstrip](assets/screenshots/photos.jpg)

## Download

Get the latest build from **Releases**:

- **Linux:** `Still-x86_64.AppImage`. Run `chmod +x Still-x86_64.AppImage`, then run the file.
- **Arch Linux:** copy the link of the `still-editor-….pkg.tar.zst` file in the release, then run `sudo pacman -U <link>`. Pacman does not update this package. Install the next release the same way.
- **Windows:** `Still-windows-x64.exe`. The app has no code signature, so SmartScreen can show a warning. Choose *More info → Run anyway*.
- **macOS** (Apple Silicon and Intel, macOS 11+): `Still-macos.dmg`. Open it and drag Still into Applications. The app is not notarized, so macOS blocks the first start. Open *System Settings → Privacy & Security* and click *Open Anyway*. You can also run `xattr -dr com.apple.quarantine /Applications/Still.app`.

GitHub Actions (`.github/workflows/release.yml`) builds a release for each `v*` tag.

## Build from source

```sh
cargo run --release                 # open the app
cargo run --release -- photo.jpg    # open a photo
./install.sh                        # install to ~/.local/bin and add a launcher
still --render "Overcast" in.RW2 out.tif   # render with a preset, without a window
```

## Features

- **Files:** JPEG, PNG, TIFF (8/16-bit), WebP, GIF, EXR and camera RAW (RW2, CR2/CR3, NEF, ARW, DNG, RAF, ORF and more). Open a file, drop it on the window, or paste it with Ctrl+V.
- **Photos:** step through a folder with the arrow keys or the filmstrip. Press M to mark a photo and N to move it to the Trash. A mark is part of the file name (`A_DSC00747.ARW`), so marks stay after you close Still.
- **Presets:** fifteen built-in presets with live thumbnails, and your own presets. Share a preset as a `.stillpreset` file.
- **Adjust:** exposure, contrast, highlights, shadows, whites, blacks, fade, white balance, saturation, vibrance, B&W, split toning and sharpness.
- **Noise reduction:** Still measures the noise in each photo. The same settings clean a night photo at ISO 25600 and leave a clean daylight photo almost unchanged.
- **Masks:** object selection, linear and radial gradients, a brush, and luminance or colour ranges. Each mask has its own adjustments, effects and glitches. **Make Transparent** makes the area of a mask transparent.
- **Layers:** add photos and text over the photo. Move, scale, turn, crop and group layers, with nine blend modes. Perspective and mesh handles bend a layer. Each layer has its own adjustments, effects and glitches: pick it under **Apply To**.
- **Text:** any installed font or your own .ttf/.otf, with gradients, outlines, shadows, and arc or wave shapes.
- **Retouch:** a clone brush. Ctrl+click to set the source, then paint.
- **Effects:** bloom, halation, astigmatism, chromatic aberration, vignette, film grain, CCD noise, scanlines, posterize and downsample.
- **Glitch:** pixel sort, data streaks, slice shift, RGB split and block compression. A seed controls each glitch, so you can get the same result again.
- **Crop:** fixed ratios, straighten, horizon level, rotate, flip and border.
- **Animations:** GIF, animated WebP and APNG open with all their frames. The edit applies to each frame, and **Export → GIF** writes the full animation.
- **Projects:** **Save** (Ctrl+S) writes the photo and the full edit to a `.still` file.
- **Export:** JPEG, PNG/TIFF (8 or 16 bits), WebP and GIF. Still keeps EXIF data and the colour profile and adds `-edited` to the file name.
- **Updates:** Still checks GitHub for a new release when it starts. It can also install updates automatically. A copy from Flatpak or a Linux package does not check: the package manager updates it.

Click the number on a slider to type a value, also a value outside the slider's range. The preview and the export use the same render.

## Plugins

Plugins add themes and preset packs. Open **Settings → Plugins** and paste a GitHub link (`someone/plugin`), or use **Import Folder…**. Each plugin has an on/off switch, **Update** and **Remove**. Only one theme is on at a time. For example, [still-glass-theme](https://github.com/asbestboi/still-glass-theme) gives Still frosted glass surfaces and a floating sidebar.

A plugin contains data only, never code. Still reads only the files that the plugin lists.

### Making a plugin

A plugin is a folder or a GitHub repository with a `still-plugin.json` at the top:

```json
{
  "id": "my-theme",
  "name": "My Theme",
  "version": "1.0.0",
  "author": "you",
  "description": "What it does",
  "theme": "theme.json",
  "presets": ["presets/looks.stillpreset"]
}
```

`theme` and `presets` are optional. Presets are `.stillpreset` files that you export from Still. A theme is a JSON file, and each field in it is optional:

```json
{
  "material": "glass",
  "sidebar": { "floating": true, "radius": 22 },
  "card": "#FFFFFF0F",
  "press": { "swell": 0.06, "bounce": 0.58 },
  "surfaces": {
    "hud":     { "tint": "#18181C", "tint_alpha": 0.34, "lift": 0.075, "rim": 0.75, "refract": 9, "bevel": 12, "shadow": 0.3 },
    "control": { "tint": "#46464E", "tint_alpha": 0.42 },
    "clear":   { "lift": 0.032, "rim": 0.62 },
    "sidebar": { "tint_alpha": 0.58, "extend": 0.32 },
    "sheet":   { "tint_alpha": 0.72 }
  }
}
```

- `material`: `glass`, or `flat` for Still's own look.
- `surfaces`: `hud` (bars over the photo), `control` (buttons), `clear` (plain buttons), `sidebar` and `sheet` (Export, Settings).
- Each surface takes `tint`, `tint_alpha`, `lift` (added light), `rim` (bright edge), `refract` and `bevel` (edge bend, in points) and `shadow`.
- `extend` (sidebar only): how much of the photo shows through the sidebar.
- `card`: the colour of the sidebar cards (`#RRGGBBAA`).
- `press`: how much a control grows when you press it, and how much it bounces (a lower value bounces more).

## Keys

| | |
|---|---|
| Ctrl+O / Ctrl+S / Ctrl+Shift+S | Open / Save project / Save As |
| Ctrl+E | Export |
| Ctrl+V | Paste an image as a layer |
| Ctrl+, / Ctrl+F | Settings / Find a control |
| Ctrl+Z / Ctrl+Shift+Z | Undo / Redo |
| `\` (hold) | Compare with the original |
| 1 to 8 | Select a sidebar tab |
| O (hold) | Show the selected mask as a red overlay |
| Alt + paint | Erase with the brush |
| Ctrl + click | Set the clone source (Retouch) |
| [ / ] | Brush size |
| Delete | Delete the selected mask or layer |
| Arrow keys (+Shift) | Move the selected layer |
| Double-click a slider | Reset the slider |
| Shift + drag a slider | Fine adjustment |
| ← / → (Photos) | Previous / next photo |
| M / N (Photos) | Mark / move to the Trash |
| Enter (Photos) | Edit the photo |
| Z / H (Photos) | Fit or 100 % / show the histogram |

## Files

Still keeps its settings, presets and the Recent list in `~/.config/still/settings.json` (Windows: `%APPDATA%\Still\settings.json`). Plugins and added fonts are in the same folder.

The interface font is Adwaita Sans, under the SIL Open Font License (`assets/fonts/OFL.txt`).

The screenshots use photos from Unsplash. The photographers are Andrew Ridley, Linh Nguyen, Kevin Young, Steve Carter, Danka & Peter, Wolfgang Lutz, Christian Joudrey, Anders Jildén, Andrew Coelho and Samuel Scrimshaw. To render them again, run the ignored `showcase` test (see `src/app.rs`).

## License

Still is free software under the GNU General Public License, version 3 or later. See [`LICENSE`](LICENSE). Copyright 2026 Adam Bauer.
