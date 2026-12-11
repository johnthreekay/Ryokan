# Themes

Ryokan comes with four themes. You can also write your own.

## Choosing a theme

Go to **Settings → General → Display**, pick a theme and click **Save**. The theme applies to everyone who opens this Ryokan, and to the sign-in page too.

<div class="shot-grid" markdown>

<figure markdown="span">
  ![A series page in the Default theme](images/theme-default.webp)
  <figcaption>Default</figcaption>
</figure>

<figure markdown="span">
  ![A series page in the Light theme](images/theme-light.webp)
  <figcaption>Light</figcaption>
</figure>

<figure markdown="span">
  ![A series page in the Kuroblack theme](images/theme-kuroblack.webp)
  <figcaption>Kuroblack</figcaption>
</figure>

<figure markdown="span">
  ![A series page in the Kokuyo theme](images/theme-kokuyo.webp)
  <figcaption>Kokuyo</figcaption>
</figure>

</div>

## Writing your own

A theme is one small CSS file that sets the colors. Ryokan mixes every tint, hover and shadow from them.

1. Find your data folder. It's `data` beside Ryokan, or `/data` in Docker, unless you moved it with `RYOKAN_DATA_DIR`.
2. Create a folder named `themes` inside it.
3. Put a file in it, for example `midnight.css`. The file name becomes the theme's name, so `midnight.css` shows up as **Midnight** and `tokyo-night.css` as **Tokyo Night**.
4. Open Settings again, pick your theme and click **Save**.

Use lower-case letters, digits, `-` and `_` in the file name. The names `default`, `light`, `kuroblack` and `kokuyo` are taken.

List only what you want to change. Anything you leave out stays as it is in Default. This is a complete theme:

```css title="midnight.css"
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

To see a change, save the file and reload the page.

!!! tip "The quickest start"
    Copy one of the themes that come with Ryokan and change its values. They're in `static/css/themes/` in the source, and each one sets every color.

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
| `--text-bright` | Headings and names. A button under the pointer gets a faint tint of it, so make it the color that stands out most. |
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

Ryokan uses each of these for text, and as a faint fill behind it in a label. Pick colors that read on your `--bg` and `--bg-card`, which on a light theme means fairly deep ones.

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
| `--shadow-color` | Shadows under menus, dialogs and posters. A light theme looks better with a softer color than black. |
| `--scrim-color` | The dimming behind a dialog. |

### Shape and type

A theme can also change these.

| Name | What it sets |
|---|---|
| `--radius-sm`, `--radius`, `--radius-lg` | The corner of small parts, of controls, and of cards and dialogs. All are `4px`. |
| `--font-body`, `--font-display`, `--font-mono` | The three typefaces. |

## Tips and tricks

Ryokan loads the file after its own stylesheets, so you can put any CSS in it. Each page has the theme's name on it, as `<html data-theme="midnight">`, for a rule that applies to one theme only.

Rules that reach into Ryokan's own class names may stop working after an update. The color names above stay the same.

## Troubleshooting

- **A custom theme is not in the list.** Check that the file ends in `.css`, sits directly in the `themes` folder, and has a name made of lower-case letters, digits, `-` and `_`.
- **The page flashes dark before a custom theme appears.** Set `--bg`, `--text` and `color-scheme` in your theme file.
- **The theme file in use was deleted.** Ryokan shows Default until you pick another theme or put the file back.

---

*Page last edited: 2026-12-11.*
