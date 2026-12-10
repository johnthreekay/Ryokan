# Themes

Ryokan comes with four themes. You can also write your own.

## Choosing a theme

Go to **Settings → General → Display**, pick a theme and click **Save**. The page changes at once. The theme applies to everyone who opens this Ryokan, and to the sign-in page too.

| Theme | What it looks like |
|---|---|
| **Default** | Dark, with violet on blue-black. |
| **Light** | White cards on a pale gray page. |
| **Kuroblack** | Dark on true black, for OLED screens, where a black pixel is switched off. |
| **Kokuyo** | Warm cream paper with brown ink and a burnt sienna accent. |

## Writing your own

A theme is one small CSS file. It says which colors to use, and Ryokan works out the rest from them: every tint, hover and shadow is mixed from the colors you give.

1. Find your data folder. It is `data` beside Ryokan, or `/data` in Docker, unless you moved it with `RYOKAN_DATA_DIR`.
2. Create a folder named `themes` inside it.
3. Put a file in it, for example `midnight.css`. The file name becomes the theme's name, so `midnight.css` shows up as **Midnight** and `tokyo-night.css` as **Tokyo Night**.
4. Open Settings again, pick your theme and click **Save**.

Use lower-case letters, digits, `-` and `_` in the file name. The names `default`, `light`, `kuroblack` and `kokuyo` are taken.

You only need to list what you want to change. Anything you leave out stays as it is in Default. This is a complete theme:

```css
:root {
    --bg: #002b36;
    --bg-card: #073642;
    --bg-elevated: #0a4352;
    --border: #124c5b;
    --text: #a7b6b8;
    --text-bright: #eee8d5;
    --text-dim: #7a9195;
    --accent: #2aa198;
    --accent-hover: #35c4b9;
}
```

While you work on it, just save the file and reload the page. There is nothing to restart.

!!! tip "The quickest start"
    Copy one of the themes that come with Ryokan and change its values. They are in `static/css/themes/` in the source, and each one sets every color.

## The colors

Every value is an ordinary CSS color, such as `#1e1e28` or `rgb(30 30 40)`.

### The page

| Name | What it colors |
|---|---|
| `color-scheme` | `dark` or `light`. Tells the browser which of its own scroll bars and form controls to use. |
| `--bg` | The page. |
| `--bg-card` | Cards, dialogs, the top bar, the sidebar. |
| `--bg-elevated` | What sits on a card: a notice, a menu, a table's heading row. |
| `--border` | The edge of a card and the lines between rows. |
| `--border-accent` | A stronger edge, for one that has to show on any surface. |

### Text

| Name | What it colors |
|---|---|
| `--text` | Ordinary text. |
| `--text-bright` | Headings and names. The faint block under a button you point at is a tint of this, so make it the color that stands out most against the page. |
| `--text-dim` | Captions, hints, and plain labels. |

### Accent and states

| Name | What it colors |
|---|---|
| `--accent` | Links, the main button of a form, whatever is selected or switched on. |
| `--accent-hover` | The accent under the pointer. |
| `--green` | Done and good. |
| `--blue` | Information. |
| `--red` | Wrong or destructive. |
| `--red-hover` | A red button under the pointer. |
| `--orange`, `--yellow` | Warnings. |
| `--lavender` | A second accent. |

Each of these is used as text, and as a faint fill behind the same text in a label. Pick colors that read on your `--bg` and `--bg-card`. On a light theme that means fairly deep colors.

### Bars

These are the solid bars under a poster in the library and beside an episode in the calendar. They follow [Sonarr's color key](calendar.md#the-colors), and bright colors work on any page color.

| Name | Library | Calendar |
|---|---|---|
| `--signal-ended` | Everything downloaded, series ended | Downloaded |
| `--signal-continuing` | Everything downloaded, still airing | Unaired |
| `--signal-missing` | Monitored episodes missing | Missing |
| `--signal-unmonitored` | Unmonitored episodes missing | On air |
| `--signal-downloading` | Downloading | Downloading |
| `--signal-ink` | The numbers written on a library bar | |

### Shadows

| Name | What it colors |
|---|---|
| `--shadow-color` | Shadows under menus, dialogs and posters. Black suits a dark theme. A light theme looks better with a softer color. |
| `--scrim-color` | The dimming behind a dialog. |

### Shape and type

A theme can also change these.

| Name | What it sets |
|---|---|
| `--radius-sm`, `--radius`, `--radius-lg` | The corner of small parts, of controls, and of cards and dialogs. All are `4px`. |
| `--font-body`, `--font-display`, `--font-mono` | The three typefaces. |

## Going further

The file is a normal stylesheet and is loaded after all of Ryokan's own, so it can hold any CSS, not only colors. Each page also has the theme's name on it, as `<html data-theme="midnight">`, if you want a rule to apply to one theme only.

Rules that reach into Ryokan's own class names may stop working after an update. The color names above are kept stable.

## Common issues

- **My theme is not in the list.** Check that the file ends in `.css`, sits directly in the `themes` folder, and has a name made of lower-case letters, digits, `-` and `_`.
- **The page flashes dark before my theme appears.** Set `--bg`, `--text` and `color-scheme` in your file. Ryokan reads those three to color the page before the stylesheets have loaded.
- **I deleted my theme's file.** Ryokan shows Default until you pick another theme or put the file back.

---

*Last updated: 2026-12-10.*
