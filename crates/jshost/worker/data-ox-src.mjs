// The §V2-F17 `data-ox-src` injection for the SSR worker — the JS twin of
// `crates/compiler/src/data_src.rs` (`inject_data_ox_src`).
//
// The browser pipeline stamps `data-ox-src="path:line"` on every top-level
// component's first rendered element through the Rust lowering
// (`lower_to_js_with_refresh`); the SSR pipeline compiles modules with
// sucrase in this worker and never saw the stamp — so every stamped element
// hydrated against SSR HTML that lacked the attribute, and React logged
// "some attributes of the server rendered HTML didn't match the client
// properties" on every page load. This module applies the SAME rule on the
// SSR side, with the same parser fidelity class (a real AST —
// `@babel/parser` — never a regex scan), so the two pipelines emit
// byte-identical attributes.
//
// The rule, ported 1:1 from data_src.rs (module doc):
// - a component is a top-level function/class declaration (including its
//   `export`-wrapped and default-export forms) or an arrow/function/class
//   expression bound to a variable, filtered by the uppercase-first name
//   rule; an anonymous default export has no name to filter and IS a
//   component (the route module's root);
// - the first element is the first JSXElement lexically inside the
//   component's first JSX-bearing `return` (fragments are transparent —
//   the fragment itself is not an element; conditional returns skip the
//   arms that render nothing; callbacks, casts and wrappers inside the
//   returned expression are descended);
// - the line is the 1-based line of the component's DECLARATION — the
//   value the overlay shows (`Card — src/islands/card.tsx:3`);
// - span surgery: only the attribute bytes are inserted, every other byte
//   (and every line count, so the dev sourcemap stays valid) is preserved;
// - idempotent: an element already carrying `data-ox-src` is skipped;
// - the no-vouch direction: a source that does not parse, a missing
//   parser, or a language neither pass owns returns null — the caller
//   serves the source as-is. A skipped stamp costs the overlay nothing;
//   a wrong one misleads it.
//
// Vue and Svelte use the template pass (a direct port of
// `inject_template_data_ox_src` — a string scanner, no parser needed): the
// first element of the `<template>` block / markup region is stamped with
// `{path}:1`.
//
// Dev-only by construction, like the Rust half: the loader only calls this
// when `OXIDE_DEV=1` (the production lowering never stamps, so a stamped
// prerender would CREATE the mismatch it exists to prevent).

import { createRequire } from 'node:module'

const require = createRequire(import.meta.url)

function tryRequire(name) {
  try {
    return require(name)
  } catch {
    return null
  }
}

// `@babel/parser` is a workspace devDependency (the same tooling shelf as
// sucrase). Absent (a pruned install, a standalone worker copy), the stamp
// degrades to a no-op — the SSR HTML simply carries no `data-ox-src`, the
// pre-fix behaviour, never a crash.
const parser = tryRequire('@babel/parser')

export const DATA_OX_SRC_ATTR = 'data-ox-src'

/**
 * Stamp the first rendered element of every top-level component in `code`
 * with `data-ox-src="{path}:{line}"` — the §V2-F17 DOM→source mapping.
 * Returns the stamped source, or `null` when nothing was stamped (a
 * language neither pass owns, an unparseable source, a missing parser, or
 * a module with no stampable element). `lang` is `tsx` | `jsx` | `vue` |
 * `svelte` (the `stamp_lang_for` spelling the dev server uses).
 */
export function injectDataOxSrc(code, lang, path) {
  if (lang === 'vue' || lang === 'svelte') return injectTemplateDataOxSrc(code, lang, path)
  if (lang !== 'tsx' && lang !== 'jsx') return null
  if (!parser) return null
  let ast
  try {
    ast = parser.parse(code, {
      sourceType: 'module',
      // The language split mirrors the Rust `source_type_for`: `tsx`
      // parses TypeScript + JSX, `jsx` parses JSX only — a `jsx` file
      // carrying an `as` cast is a Rust parse failure (no stamp), never a
      // stamp the browser side would not also produce.
      plugins: lang === 'tsx' ? ['typescript', 'jsx'] : ['jsx'],
      // Babel drops parentheses by default; the Rust walk descends
      // ParenthesizedExpression explicitly (the common multi-line render
      // shape), so keep the nodes.
      createParenthesizedExpressions: true,
    })
  } catch {
    return null
  }
  const edits = collectComponentEdits(ast.program, code, path)
  if (edits.length === 0) return null
  // One insert per element, descending by position for splice safety
  // (the `inject_react_refresh` emit order the Rust half uses).
  edits.sort((a, b) => b.at - a.at)
  let out = code
  for (const { at, text } of edits) out = out.slice(0, at) + text + out.slice(at)
  return out
}

// ---------------------------------------------------------------------------
// JSX pass (the `tsx` / `jsx` half)
// ---------------------------------------------------------------------------

const isComponentName = (name) =>
  typeof name === 'string' && name.length > 0 && name[0] >= 'A' && name[0] <= 'Z'

function fnBodySource(fn) {
  if (!fn.body) return null
  return { kind: 'statements', stmts: fn.body.body }
}

function arrowSource(arrow) {
  if (arrow.body && arrow.body.type === 'BlockStatement') {
    return { kind: 'statements', stmts: arrow.body.body }
  }
  return { kind: 'implicit', expr: arrow.body }
}

function pushIfComponent(name, declStart, source, out) {
  if (isComponentName(name)) out.push({ declStart, source })
}

function pushBoundComponent(decl, out) {
  const init = decl.init
  if (!init) return
  if (!decl.id || decl.id.type !== 'Identifier') return
  let declStart
  let source
  if (init.type === 'ArrowFunctionExpression') {
    declStart = init.start
    source = arrowSource(init)
  } else if (init.type === 'FunctionExpression') {
    if (!init.body) return
    declStart = init.start
    source = { kind: 'statements', stmts: init.body.body }
  } else if (init.type === 'ClassExpression') {
    declStart = init.start
    source = { kind: 'class', body: init.body }
  } else {
    return
  }
  pushIfComponent(decl.id.name, declStart, source, out)
}

// Walk the program's top-level statements and collect every component
// candidate (the module doc's rule). Mirrors the Rust
// `collect_component_candidates` statement table — the two surfaces must
// recognize the same components.
function collectComponentCandidates(program) {
  const out = []
  for (const stmt of program.body) {
    if (stmt.type === 'FunctionDeclaration') {
      const source = fnBodySource(stmt)
      if (source) pushIfComponent(stmt.id ? stmt.id.name : '', stmt.start, source, out)
    } else if (stmt.type === 'ClassDeclaration') {
      pushIfComponent(stmt.id ? stmt.id.name : '', stmt.start, { kind: 'class', body: stmt.body }, out)
    } else if (stmt.type === 'VariableDeclaration') {
      for (const decl of stmt.declarations) pushBoundComponent(decl, out)
    } else if (stmt.type === 'ExportNamedDeclaration') {
      const d = stmt.declaration
      if (!d) continue
      if (d.type === 'FunctionDeclaration') {
        const source = fnBodySource(d)
        if (source) pushIfComponent(d.id ? d.id.name : '', d.start, source, out)
      } else if (d.type === 'ClassDeclaration') {
        pushIfComponent(d.id ? d.id.name : '', d.start, { kind: 'class', body: d.body }, out)
      } else if (d.type === 'VariableDeclaration') {
        for (const decl of d.declarations) pushBoundComponent(decl, out)
      }
    } else if (stmt.type === 'ExportDefaultDeclaration') {
      const d = stmt.declaration
      if (d.type === 'FunctionDeclaration') {
        // A default export is the module's root component whether or not
        // it carries a name (the anonymous route-module form) — no name
        // filter here.
        const source = fnBodySource(d)
        if (source) out.push({ declStart: d.start, source })
      } else if (d.type === 'ClassDeclaration' || d.type === 'ClassExpression') {
        out.push({ declStart: d.start, source: { kind: 'class', body: d.body } })
      } else if (d.type === 'ArrowFunctionExpression') {
        out.push({ declStart: d.start, source: arrowSource(d) })
      } else if (d.type === 'FunctionExpression') {
        const source = fnBodySource(d)
        if (source) out.push({ declStart: d.start, source })
      }
    }
  }
  return out
}

function collectComponentEdits(program, code, path) {
  const edits = []
  for (const candidate of collectComponentCandidates(program)) {
    let element = null
    if (candidate.source.kind === 'statements') {
      element = firstReturnedElement(candidate.source.stmts)
    } else if (candidate.source.kind === 'implicit') {
      element = firstElementInExpression(candidate.source.expr)
    } else {
      element = firstElementInClass(candidate.source.body)
    }
    if (!element) continue
    const opening = element.openingElement
    if (carriesStamp(opening)) continue
    const value = `${path}:${lineOf(code, candidate.declStart)}`
    const edit = stampEdit(opening, code, value)
    if (!edit) continue
    edits.push(edit)
  }
  return edits
}

// The insertion point and text for one opening element: just before the
// tag's closing `>` (or before the `/` of a self-closing tag, so the slash
// stays attached to the angle bracket). Defensive about the tag text's
// tail — a shape the parser does not document today skips the stamp
// instead of corrupting the source.
function stampEdit(opening, code, value) {
  const end = opening.end
  if (typeof end !== 'number' || end < 1 || end > code.length) return null
  let at
  if (opening.selfClosing) {
    if (code.slice(end - 2, end) !== '/>') return null
    at = end - 2
  } else {
    if (code[end - 1] !== '>') return null
    at = end - 1
  }
  return { at, text: ` ${DATA_OX_SRC_ATTR}="${value}"` }
}

// Whether the opening element already carries the stamp attribute (the
// idempotency rule).
function carriesStamp(opening) {
  return (opening.attributes ?? []).some(
    (attr) =>
      attr.type === 'JSXAttribute' &&
      attr.name &&
      attr.name.type === 'JSXIdentifier' &&
      attr.name.name === DATA_OX_SRC_ATTR,
  )
}

// The 1-based line of a byte offset (the enrich arithmetic the surfaces
// share; a multi-byte character does not shift the count).
function lineOf(code, offset) {
  const start = Math.min(offset, code.length)
  let line = 1
  for (let i = 0; i < start; i++) if (code[i] === '\n') line++
  return line
}

// The first JSX element inside a component's statements: the first
// JSX-bearing `return` wins (an earlier `return null` skips to the next
// statement), descending through the statement containers a render path
// uses (blocks, conditionals, try arms, loops, switches, labels).
function firstReturnedElement(stmts) {
  for (const stmt of stmts) {
    const el = firstElementInStatement(stmt)
    if (el) return el
  }
  return null
}

// One statement's JSX-bearing return, or the descent into its containers.
function firstElementInStatement(stmt) {
  switch (stmt.type) {
    case 'ReturnStatement':
      return stmt.argument ? firstElementInExpression(stmt.argument) : null
    case 'BlockStatement':
      return firstReturnedElement(stmt.body)
    case 'IfStatement':
      return (
        firstElementInStatement(stmt.consequent) ??
        (stmt.alternate ? firstElementInStatement(stmt.alternate) : null)
      )
    case 'TryStatement': {
      let el = firstReturnedElement(stmt.block.body)
      if (el) return el
      if (stmt.handler) {
        el = firstReturnedElement(stmt.handler.body.body)
        if (el) return el
      }
      if (stmt.finalizer) {
        el = firstReturnedElement(stmt.finalizer.body)
        if (el) return el
      }
      return null
    }
    case 'SwitchStatement':
      for (const c of stmt.cases) {
        const el = firstReturnedElement(c.consequent)
        if (el) return el
      }
      return null
    case 'ForStatement':
    case 'ForInStatement':
    case 'ForOfStatement':
    case 'WhileStatement':
    case 'DoWhileStatement':
      return firstElementInStatement(stmt.body)
    case 'LabeledStatement':
      return firstElementInStatement(stmt.body)
    default:
      return null
  }
}

// A class component renders from its method bodies (the `render` method
// in React, the class form of a Solid/Svelte component): walk the
// elements in declaration order, the first JSX-bearing member wins.
function firstElementInClass(classBody) {
  for (const member of classBody.body) {
    if (member.type === 'ClassMethod') {
      if (!member.body) continue
      const el = firstReturnedElement(member.body.body)
      if (el) return el
    } else if (member.type === 'ClassProperty' || member.type === 'ClassPrivateProperty') {
      if (member.value) {
        const el = firstElementInExpression(member.value)
        if (el) return el
      }
    }
  }
  return null
}

// The first JSX element lexically inside a returned expression, in
// pre-order: the element itself stops the walk; fragments are
// transparent (their first element child is the answer); wrappers
// (await, TS casts, logical and conditional arms, call/new arguments,
// array elements, object values, callback bodies) are descended.
function firstElementInExpression(expr) {
  if (!expr || typeof expr.type !== 'string') return null
  switch (expr.type) {
    case 'JSXElement':
      return expr
    case 'JSXFragment': {
      for (const child of expr.children) {
        if (child.type === 'JSXElement') return child
        if (child.type === 'JSXFragment') {
          // The Rust walk descends exactly one nested fragment level,
          // and only its element children — mirror that, quirks included.
          for (const inner of child.children) {
            if (inner.type === 'JSXElement') return inner
          }
        } else if (child.type === 'JSXExpressionContainer') {
          const inner = child.expression
          if (inner && inner.type !== 'JSXEmptyExpression') {
            const el = firstElementInExpression(inner)
            if (el) return el
          }
        }
      }
      return null
    }
    case 'ConditionalExpression':
      return firstElementInExpression(expr.consequent) ?? firstElementInExpression(expr.alternate)
    case 'ParenthesizedExpression':
      return firstElementInExpression(expr.expression)
    case 'LogicalExpression':
      return firstElementInExpression(expr.left) ?? firstElementInExpression(expr.right)
    case 'AwaitExpression':
      return firstElementInExpression(expr.argument)
    case 'TSAsExpression':
    case 'TSSatisfiesExpression':
    case 'TSNonNullExpression':
      return firstElementInExpression(expr.expression)
    case 'ArrowFunctionExpression':
      return expr.body.type === 'BlockStatement'
        ? firstReturnedElement(expr.body.body)
        : firstElementInExpression(expr.body)
    case 'FunctionExpression':
      return expr.body ? firstReturnedElement(expr.body.body) : null
    case 'ArrayExpression': {
      for (const el of expr.elements) {
        if (!el) continue
        const target = el.type === 'SpreadElement' ? el.argument : el
        const found = firstElementInExpression(target)
        if (found) return found
      }
      return null
    }
    case 'ObjectExpression': {
      for (const prop of expr.properties) {
        if (prop.type === 'ObjectProperty') {
          const found = firstElementInExpression(prop.value)
          if (found) return found
        } else if (prop.type === 'ObjectMethod') {
          // The Rust half sees the method as a function-valued property
          // and descends into its body — same walk, Babel spelling.
          const found = prop.body ? firstReturnedElement(prop.body.body) : null
          if (found) return found
        }
        // A spread in an object literal carries no rendered element.
      }
      return null
    }
    // The JSX inside a `React.createElement(...)` or `items.map(...)`
    // call argument is what the call renders.
    case 'CallExpression':
    case 'NewExpression': {
      for (const arg of expr.arguments) {
        if (!arg || arg.type === 'ArgumentPlaceholder') continue
        const target = arg.type === 'SpreadElement' ? arg.argument : arg
        const found = firstElementInExpression(target)
        if (found) return found
      }
      return null
    }
    default:
      return null
  }
}

// ---------------------------------------------------------------------------
// Template pass (the `vue` / `svelte` half) — a direct port of
// `inject_template_data_ox_src`. A string scanner, no parser: the first
// element of the Vue `<template>` block or the Svelte markup region is
// stamped with `{path}:1`.
// ---------------------------------------------------------------------------

function injectTemplateDataOxSrc(code, lang, path) {
  const region = templateRegion(code, lang)
  if (!region) return null
  const regionText = code.slice(region.start, region.end)
  const tag = firstOpeningTag(regionText)
  if (!tag) return null
  // The full opening tag (from `<` to `>`) is the idempotency scan's
  // scope — a hand-written or previously-stamped attribute sits anywhere
  // in the tag's head.
  const tagHeadLen = openingTagEnd(regionText.slice(tag.nameStartInRegion)) ?? 0
  const tagHeadEnd = tag.nameStartInRegion + tagHeadLen
  if (carriesTemplateStamp(regionText.slice(tag.nameStartInRegion, tagHeadEnd))) return null
  // The absolute insertion offset in the full source.
  const absNameEnd = region.start + tag.nameEndInRegion
  const at = insertionOffset(code, absNameEnd)
  if (at === null) return null
  const text = ` ${DATA_OX_SRC_ATTR}="${path}:1"`
  return code.slice(0, at) + text + code.slice(at)
}

// The range of the template region the stamp scans: a Vue SFC's
// `<template>...</template>` block (the block's inner content, after the
// opening tag and before the closing tag), or a Svelte file's markup
// region (everything after the last `</script>` close — the markup that
// follows the script block(s); a file with no script block is all
// markup).
function templateRegion(code, lang) {
  if (lang === 'vue') {
    const open = findTagOpen(code, 'template')
    if (!open) return null
    const close = findTagClose(code, 'template', open.end)
    if (!close) return null
    return { start: open.end, end: close.start }
  }
  if (lang === 'svelte') {
    let searchFrom = 0
    let afterLastScript = 0
    for (;;) {
      const close = findTagClose(code, 'script', searchFrom)
      if (!close) break
      afterLastScript = close.end
      searchFrom = close.end
    }
    return { start: afterLastScript, end: code.length }
  }
  return null
}

// The first opening tag `name` in `code` (e.g. `<template>`, `<script>`).
// Returns the whole tag's range, or null when absent.
function findTagOpen(code, name) {
  const needle = `<${name}`
  const start = code.indexOf(needle)
  if (start < 0) return null
  const after = start + needle.length
  const gt = code.indexOf('>', after)
  if (gt < 0) return null
  return { start, end: gt + 1 }
}

// The first closing tag `</name>` at or after `from`. Returns the whole
// tag's range, or null when absent.
function findTagClose(code, name, from) {
  const needle = `</${name}`
  const start = code.indexOf(needle, from)
  if (start < 0) return null
  const after = start + needle.length
  const gt = code.indexOf('>', after)
  if (gt < 0) return null
  return { start, end: gt + 1 }
}

// The first opening element tag inside the template region: the tag's
// name span (the offset in the region where the tag name ends — the
// insertion point for the attribute lands just after the name, before any
// existing attributes or the closing `>`/`/>`). A `<` that is not
// followed by a tag-name char (a `</`, a `<!--` comment, or a `<` text
// node) is skipped; the first real element wins.
function firstOpeningTag(region) {
  let i = 0
  while (i < region.length) {
    if (region[i] !== '<') {
      i++
      continue
    }
    const next = region[i + 1]
    if (next === undefined) return null
    // `</` is a closing tag — skip to its `>`.
    if (next === '/') {
      const gt = region.indexOf('>', i + 2)
      if (gt < 0) return null
      i = gt + 1
      continue
    }
    // `<!--` is a comment — skip to `-->`.
    if (region.startsWith('<!--', i)) {
      const end = region.indexOf('-->', i + 4)
      if (end < 0) return null
      i = end + 3
      continue
    }
    // `<!` (doctype/declaration) — skip to `>`.
    if (next === '!') {
      const gt = region.indexOf('>', i + 2)
      if (gt < 0) return null
      i = gt + 1
      continue
    }
    // A tag name char (a letter) — this is an opening element.
    if (/[A-Za-z]/.test(next)) {
      let j = i + 1
      while (j < region.length && /[A-Za-z0-9\-:_\.]/.test(region[j])) j++
      return { nameStartInRegion: i, nameEndInRegion: j }
    }
    // A bare `<` followed by something else — skip the char.
    i++
  }
  return null
}

// The length of the opening tag's head — from the leading `<` to and
// including the closing `>` or `/>`. Returns null for a tag with no
// closing `>` (an honest no-op the caller treats as zero).
function openingTagEnd(tag) {
  let inSingle = false
  let inDouble = false
  for (let i = 0; i < tag.length; i++) {
    const c = tag[i]
    if (c === "'" && !inDouble) inSingle = !inSingle
    else if (c === '"' && !inSingle) inDouble = !inDouble
    else if (c === '>' && !inSingle && !inDouble) return i + 1
  }
  return null
}

// Whether the opening tag's head already carries the stamp attribute —
// the idempotency guard.
function carriesTemplateStamp(tagHead) {
  return tagHead.includes(DATA_OX_SRC_ATTR)
}

// The offset (in the full source) where the attribute text goes: just
// before the tag's closing `>` (or before the `/` of a self-closing tag,
// so the slash stays attached to the angle bracket). `nameEnd` is the
// absolute offset where the tag name ends; the scan walks forward from
// there to find the closing `>` or `/>`, skipping attributes and
// whitespace. Returns null for a tag shape the scan cannot safely
// attribute.
function insertionOffset(code, nameEnd) {
  let inSingle = false
  let inDouble = false
  for (let i = nameEnd; i < code.length; i++) {
    const c = code[i]
    if (c === "'" && !inDouble) inSingle = !inSingle
    else if (c === '"' && !inSingle) inDouble = !inDouble
    else if ((c === '/' || c === '>') && !inSingle && !inDouble) return i
  }
  return null
}
