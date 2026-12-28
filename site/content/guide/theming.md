---
title: Theming
order: 4
---
# Theming

Pages are styled by [Drizzle](https://github.com/thombruce/drizzle), a classless stylesheet the engine serves at `/style.css`. Its look comes from CSS variables, so a site re-themes by setting a few of them in a stylesheet of its own.

## A site stylesheet

Put a stylesheet in the site's assets and name it with `Site::stylesheet`; every page links it after Drizzle's:

```rust
static ASSETS: Dir = include_dir!("$CARGO_MANIFEST_DIR/assets");

Site::new(&CONTENT)
    .assets(&ASSETS)
    .stylesheet("site.css")
```

```css
/* assets/site.css */
:root {
  --color-link: #0f766e;        /* links, buttons, focus rings */
  --color-link-hover: #115e59;
  --radius: 0.25rem;
  --font-family-base: "Atkinson Hyperlegible", system-ui, sans-serif;
}
```

Every colour, size, gutter, radius and font in Drizzle is a variable; `--color-link` alone recolours links, buttons and focus rings. The full list, with defaults, is Drizzle's `css/tokens.css`.

**Dark mode** follows the visitor's system. Its values are the `--dark-*` variables, so set those for the dark theme:

```css
:root {
  --color-link: #0f766e;
  --dark-color-link: #5eead4;
}
```

**Your rules win.** Drizzle's styles sit in [cascade layers](https://developer.mozilla.org/en-US/docs/Web/CSS/@layer), and styles outside a layer beat every layer whatever their specificity. So a plain `li { margin: 0 }` in your stylesheet overrides Drizzle's lists, with no `!important` or extra selectors needed.

## Patterns Drizzle recognises

Drizzle styles markup by its structure, so the HTML your pages and routes emit needs no classes for these:

- **Action forms:** a form holding only buttons (and hidden inputs), like Log out or a Delete beside a row, sits inline.
- **Checklists:** a list whose items start with a checkbox drops its bullets. Markdown task lists (`- [ ] item`) render this way, and so does a list whose checkbox is first in a `label` or a `form`.
- **Icons:** an `<svg>` in a button, link, label or summary sits in the line, sized to the text (`--icon-size`).
- **Icon buttons:** a button with an `aria-label` and only an `<svg>` is quiet: muted, with no background until hovered. The label is its accessible name, as an icon has no text.

## Icons

Bring your own icon set; Drizzle sizes and colours what you use. An SVG sprite in your assets keeps it to one cached file:

```rust
// A button with only an icon: the aria-label names it, the SVG is decoration.
button aria-label="Delete" {
    svg aria-hidden="true" {
        use href=(format!("{}#trash", content.asset_href("icons.svg"))) {}
    }
}
```

An icon drawn with `currentColor` takes the text colour, so it follows the theme and dark mode.
