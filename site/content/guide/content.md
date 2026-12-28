---
title: Content
order: 1
---
# Content

The `content/` tree maps directly onto routes:

```
content/index.md        → /              (the home page)
content/about.md        → /about
content/blog/           → /blog          (a listing of everything inside)
content/blog/index.md   → optional: the listing's title, nav entry, and intro
content/blog/hello.md   → /blog/hello
```

Names are lowercase letters, digits, and hyphens. `_`- and `.`-prefixed entries and non-Markdown files are ignored.

Pages are [CommonMark](https://commonmark.org), plus task lists:

```markdown
- [x] Write the post
- [ ] Publish it
```

They render as a checklist on the web (Drizzle drops the bullets for a list whose items start with a checkbox; keep the list tight, without blank lines between items, or the bullets stay) and as ☑/☐ over SSH:

- [x] Write the post
- [ ] Publish it

## Frontmatter

Frontmatter is optional flat `key: value` between `---` lines. The built-in keys:

- `title`: else the first `# heading`, else the filename.
- `nav` and `order`: add the page to the nav under that label, in that order.
- `date`: shown in the `post` layout's byline.
- `layout`: render this page with a named [layout](/guide/layouts).

The root `index.md`'s `site` key names the site, shown after every page title.

## Directory rules

A directory's `index.md` may set rules for the pages beneath it. Each is inherited until a deeper `index.md` overrides it, and rules in the root `index.md` apply site-wide.

- `required`: comma-separated keys every page must set.
- `sort`: order the listing by `key`, or `-key` for descending.
- `strict`: reject keys that aren't built in or required.
- `default_layout`, `default_index_layout`: the layout for pages, and for listings, that don't choose one.

A blog, for example:

```markdown
---
title: Blog
nav: Blog
required: title, date
sort: -date
default_layout: post
---
```

## Errors

Malformed frontmatter, bad names, unknown layouts, and two files claiming one route stop the site at startup with an error naming the file. Broken content never reaches a visitor.
