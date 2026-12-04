# Provider marks

The marks the desktop client shows beside a model to say whose model it is.

- `claude.svg`: shown beside Anthropic's models (the `anthropic` provider and
  the `claude_code` transport). Source: `icons/claude.svg` of the
  simple-icons npm package, version 16.32.0, licence CC0 1.0. The file is
  unchanged.
- `anthropic.svg`: the company mark, kept for a provider row that names the
  company rather than a model. Source: `icons/anthropic.svg` of the same
  package and version, licence CC0 1.0. The file is unchanged.

OpenAI's models carry no vendor mark: the desktop draws a plain ring of
Omnix's own beside them (`OPENAI_GLYPH` in
`apps/omnix-desktop/ui/js/marks.js`). A local model and any other provider
get no mark.

The Claude and Anthropic marks are trademarks of Anthropic, used here only
to identify that provider's models, never as part of Omnix's identity
(DESIGN.md, "Provider marks"). Each is a 24 by 24 viewBox drawn in
`currentColor`, so it takes the text colour of the row it sits in and never
carries a brand colour.
