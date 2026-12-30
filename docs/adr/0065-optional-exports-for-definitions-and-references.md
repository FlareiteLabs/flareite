# ADR 0065: Optional exports for definitions and references

- **Status:** Accepted
- **Date:** 2026-12-30

## Context

An extension's code could complete and describe its languages' documents (`provide-completions`,
`provide-hover`), but not say where a name is defined or used. Go to Definition and Find
References came from a language server or, without one, from the language's symbol query
([ADR 0060](0060-symbol-queries-file-bytes-and-file-prompts.md)), which only searches the
document. The WIT extension, which checks packages with wasm-tools' own parser and has no
language server, could go to a name defined in the same file but not to one defined in another
file of the package or in a dependency.

The fix needs two new provider exports, and that's where API 2 had no room. Wasmtime's
generated bindings look up every export of their world when a component is instantiated, and
refuse a component that lacks one. Adding exports to the `extension` world would make Flareite
refuse every extension built against 2.0 through 2.6, which is a breaking change, not a minor
version.

## Decisions

- **Two worlds.** `world.wit` keeps the exports of 2.0 through 2.6 in a world named
  `extension-base`. `extension` is `include extension-base;` plus the exports added since. The
  SDK and extensions build against `extension`, unchanged. The host generates its bindings from
  `extension-base`, so it requires only what every 2.x component has.
- **Newer exports are looked up.** After instantiating a component, the worker looks up each
  newer export by name (`provide-definition`, `provide-references`) and keeps a typed function
  for it if it's there. A request to a component without it gets "nothing known", as from a
  provider that doesn't know the name, so the next provider or the symbol query answers. Exports
  added later in version 2 follow the same pattern, and version 3 can fold them back into one
  world.
- **API 2.7.** `language-features` gains `location-request` (a document, its version, a
  position) and `location` (an absolute path and a range). `provide-definition` returns
  `option<location>` and `provide-references` `option<list<location>>`: `none` means "not a name
  I know", and an empty list "no references". The SDK's `Extension` trait has defaults that
  answer `None`.
- **Manifest providers.** `[[definition_providers]]` and `[[reference_providers]]` take
  `languages`, like hover providers, at most 10 each, and need `documents_read`.
- **Who answers.** A language server with the capability answers alone, as before. Otherwise the
  providers are asked in turn, the first `Some` wins, and the symbol query answers if none does.
  Answers wait at most two seconds; at most 10,000 references are kept; a location whose path
  isn't absolute (or is over 4 KiB), or whose range ends before it starts, is dropped.
- **Ranges are in the file as the extension read it**, in UTF-8 columns like every other
  position in the API. `files::read-file` reads open documents live, so an edited file's
  locations match what the user sees.

## Consequences

- Extensions built against 2.0 through 2.6 load and work unchanged; this was checked by loading
  the YAML extension, built against 2.6.0, with a definition provider declared but not exported.
- The WIT extension answers Go to Definition and Find References across a package's files and
  its `deps`, and from a dependency's file into the packages that use it.
- A later minor version that adds an export must add it to `extension`, not `extension-base`,
  and look it up in the worker.

## Alternatives considered

- **API 3.0.** A new major version for two optional functions would make every extension
  rebuild and re-declare `api_version` for nothing it uses.
- **Commands instead of exports**, the version 1 pattern (a hidden command, a getter for what
  it was run for, a setter for the answer). Version 2 removed it on purpose
  ([ADR 0051](0051-extension-api-2.md)).
- **One generic `provide` export taking a request variant.** It would need to exist from 2.0 to
  avoid this problem, and the `event` variant shows why a variant can't gain cases within a
  major version.
- **Making the symbol query search other files.** It can't know a language's rules for what's
  in scope, imports, or dependencies.
