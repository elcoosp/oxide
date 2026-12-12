// Node ESM loader hook: transform .tsx / .jsx / .vue / .svelte to plain JS.
//
// - `.tsx` / `.jsx`: transformed with sucrase (JSX + TypeScript).
// - `.vue`:  parsed + compiled via `@vue/compiler-sfc` (inlineTemplate
//            so the emitted module has one default export).
// - `.svelte`: compiled via `svelte/compiler` with `generate: "ssr"`
//            so the module can be evaluated inside the SSR worker.
//
// `oxide dev` and `oxide render` load user code through this hook at
// module-evaluation time; `oxide build` uses the CLI precompile pass
// instead (see crates/cli/src/precompile.rs) which produces the same
// JS shape on disk.
//
// sucrase / @vue/compiler-sfc / svelte are resolved relative to this file,
// so the workspace root's node_modules must contain them (pnpm workspace
// install handles that). Absence of a given package degrades gracefully:
// the loader falls through to `nextLoad` and Node's native .ts stripping.
import { readFile } from 'node:fs/promises'
import { readFileSync, existsSync, statSync } from 'node:fs'
import { fileURLToPath, pathToFileURL } from 'node:url'

// Windows canonicalize() yields verbatim paths (`\\?\D:\...`); pathToFileURL
// does not understand the prefix and produces an invalid URL (import then
// fails with "Invalid URL"). Strip it before every file-URL conversion.
function plainWindowsPath(p) {
  return String(p)
    .replace(/^\\\\\?\\UNC\\/, "\\\\")
    .replace(/^\\\\\?\\/, "");
}
function fileUrlHref(p) {
  return pathToFileURL(plainWindowsPath(p)).href;
}
import { join, dirname, resolve as resolvePath } from 'node:path'
import { createRequire } from 'node:module'
import { loadSolidBabel, solidBabelTransform } from './solid-babel.mjs'
import { injectDataOxSrc } from './data-ox-src.mjs'

const require = createRequire(import.meta.url)

function tryRequire(name) {
  try { return require(name) } catch { return null }
}

let sucrase = tryRequire('sucrase')
let vueSfc = tryRequire('@vue/compiler-sfc')
let svelteCompiler = tryRequire('svelte/compiler')

// Tooling packages resolve from the worker's own location (workspace-root
// install) ONCE at process start. If node_modules was pruned and recreated
// after this process started, the cached `null` would stick forever — retry
// from the PROJECT root (OXIDE_ROOT) at call time. The app root walks up to
// the same workspace install, so one hit covers every framework package.
function retryToolingFromRoot(name, current) {
  if (current) return current
  if (!OXIDE_ROOT) return current
  try {
    return createRequire(join(OXIDE_ROOT, 'package.json'))(name)
  } catch {
    return current
  }
}
const solidJsxOxc = (() => {
  const m = tryRequire('solid-jsx-oxc')
  return m ? (m.default ?? m) : null
})()

// §6.3: which framework's JSX compiler to use for `.tsx`/`.jsx`. The CLI
// sets this before spawning the worker (the adapter name from the loaded
// config): `react` (default) or `solid`. Vue and Svelte entries have their
// own SFC compilers below.
const FRAMEWORK = (process.env.OXIDE_FRAMEWORK ?? 'react').toLowerCase()

// §13.3 / SPEC-14: HMR module-graph versioning.
//
// The config file imports page/layout components STATICALLY:
//   import Home from './src/routes/index/page.tsx'
// When dev re-imports the config at `config.ts?v=<gen>`, that produces a
// fresh config module — but its STATIC imports still resolve to the SAME
// URL as before, so Node's ESM cache serves the old module.
//
// Fix: in dev, version every component file under <OXIDE_ROOT>/src/ with
// a `?v=<gen>` suffix, mirroring what the loader path already does for
// page.server.ts via content-hashed temp files. The generation is written
// by the Rust watcher on each `framework:invalidate` (see
// `crates/cli/src/lib.rs::invalidate_framework_modules`), so every file
// edit produces a fresh URL for the transitively-imported components.
const OXIDE_DEV = process.env.OXIDE_DEV === '1'
const OXIDE_ROOT = process.env.OXIDE_ROOT || ''

function currentGeneration() {
  if (!OXIDE_ROOT) return '0'
  try {
    return readFileSync(join(OXIDE_ROOT, '.oxide/hmr-generation'), 'utf8').trim() || '0'
  } catch {
    return '0'
  }
}

// A component file the loader can meaningfully re-evaluate. If it's not
// one of these, or it already has a `?v=`, leave the URL alone.
function isDevComponentUrl(url) {
  if (!url.startsWith('file://')) return false
  if (url.includes('node_modules')) return false
  if (url.includes('?v=')) return false
  if (!/\.(tsx|jsx|vue|svelte)(\?|$)/.test(url)) return false
  if (!OXIDE_ROOT) return false
  // Must be under <root>/src/. Compare path-to-path (both normalized to
  // forward slashes): string-concatenating a `file://` prefix breaks on
  // Windows, where OXIDE_ROOT is `D:\...` while the URL is
  // `file:///D:/...` (three slashes) with `%20`-style escaping.
  const root = OXIDE_ROOT.replace(/\\/g, '/').replace(/\/+$/, '')
  let path = ''
  try {
    path = fileURLToPath(url).replace(/\\/g, '/')
  } catch {
    return false
  }
  return path.startsWith(root + '/src/')
}

// Extensionless relative imports (bundler-style) — the dev render bug.
//
// Node's ESM resolver rejects `./lib/env`, `../components/interior`
// (directory -> index.ts) and friends with ERR_MODULE_NOT_FOUND *before*
// any loader hook can help: the old resolve() delegated to nextResolve()
// first, so every extensionless relative import in a page failed the dev
// render with `Cannot find module '<abs path without extension>'` even
// though the file (lib/env.ts, components/interior/index.ts, ...) exists.
// The loader path (oxide-worker.mjs `resolveRelative`) already knew how
// to resolve these — the dev component path simply never did.
//
// Resolve relative specifiers against the filesystem here, mirroring that
// helper: exact file, then .ts/.tsx/.js/.jsx/.mjs/.cjs/.mts/.cts/.css,
// then <dir>/index.<ext>.
//
// Single-React dedup for linked @oxide-fw/* packages — the dev render bug #2.
//
// @oxide-fw/react (linked to <repo>/oxide/packages/react) imports
// 'react'/'react-dom'; Node resolves those from the package's REAL path,
// so they land in oxide/node_modules/.pnpm — a SECOND copy of React next
// to the site's own (rdm-studio/node_modules/.pnpm). SSR then renders
// with oxide's react-dom while components (lucide-react, ...) call hooks
// from the site's react: the dispatcher is null for that copy and every
// route dies with `Cannot read properties of null (reading 'useContext')`
// (OX-500). The vendored layout never hit this: vendor/ lived inside the
// workspace, so every import resolved to the site's single copy.
//
// Fix: bare 'react'/'react-dom' specifiers (and subpaths) resolve to the
// PROJECT's node_modules (<OXIDE_ROOT>/node_modules/<pkg>), which the
// site's own install already symlinks to its single React. Every import
// in the worker — site code and framework dist alike — then shares one
// copy, and the framework's transitive deps (scheduler, ...) resolve
// from the same tree. Falls through to Node when the project has no such
// install, so non-React projects are unaffected.
const REACT_DEDUP_PKGS = ['react', 'react-dom']

function tryResolveReactAlias(specifier) {
  const slash = specifier.indexOf('/')
  const pkg = slash === -1 ? specifier : specifier.slice(0, slash)
  if (!REACT_DEDUP_PKGS.includes(pkg)) return null
  if (!OXIDE_ROOT) return null
  const sub = slash === -1 ? '' : specifier.slice(slash + 1)
  const base = join(OXIDE_ROOT, 'node_modules', pkg, sub)
  const candidates = [base]
  for (const ext of ['.js', '.mjs', '.cjs']) candidates.push(base + ext)
  candidates.push(join(base, 'index.js'))
  for (const cand of candidates) {
    try {
      if (existsSync(cand) && statSync(cand).isFile()) return cand
    } catch { /* next candidate */ }
  }
  return null
}
const RESOLVE_EXTENSIONS = ['.ts', '.tsx', '.js', '.jsx', '.mjs', '.cjs', '.mts', '.cts', '.css']
const RESOLVE_INDEX_EXTENSIONS = ['.ts', '.tsx', '.js', '.jsx', '.mjs', '.mts', '.cts']

function tryResolveRelative(specifier, parentURL) {
  if (specifier.includes('?') || specifier.includes('#')) return null
  let parentPath
  try {
    const bareParent = parentURL.split('?')[0].split('#')[0]
    parentPath = fileURLToPath(bareParent)
  } catch {
    return null
  }
  const base = resolvePath(dirname(parentPath), specifier)
  const candidates = [base]
  for (const ext of RESOLVE_EXTENSIONS) candidates.push(base + ext)
  for (const ext of RESOLVE_INDEX_EXTENSIONS) candidates.push(join(base, 'index' + ext))
  for (const cand of candidates) {
    try {
      if (existsSync(cand) && statSync(cand).isFile()) return cand
    } catch { /* next candidate */ }
  }
  return null
}

function versionDevComponentUrl(url) {
  if (!OXIDE_DEV) return url
  if (!isDevComponentUrl(url)) return url
  const gen = currentGeneration()
  const sep = url.includes('?') ? '&' : '?'
  return url + sep + 'v=' + gen
}

export async function resolve(specifier, context, nextResolve) {
  const reactAlias = tryResolveReactAlias(specifier)
  if (reactAlias) {
    return { url: fileUrlHref(reactAlias), shortCircuit: true }
  }
  if (
    (specifier.startsWith('./') || specifier.startsWith('../')) &&
    typeof context.parentURL === 'string' &&
    context.parentURL.startsWith('file://')
  ) {
    const resolvedPath = tryResolveRelative(specifier, context.parentURL)
    if (resolvedPath) {
      const url = versionDevComponentUrl(fileUrlHref(resolvedPath))
      return { url, shortCircuit: true }
    }
    // No filesystem hit — fall through to nextResolve so Node reports
    // its usual ERR_MODULE_NOT_FOUND for a genuinely missing module.
  }
  const result = await nextResolve(specifier, context)
  if (!OXIDE_DEV) return result
  if (!isDevComponentUrl(result.url)) return result
  const gen = currentGeneration()
  const sep = result.url.includes('?') ? '&' : '?'
  return { ...result, url: result.url + sep + 'v=' + gen }
}

// SPEC-15-C: dev-time plugin transform. `oxide dev` writes the list of
// `kind: "js"` plugins to `.oxide/dev-plugins.json` at start. Each is a
// Node ESM module; we import it ONCE (cache by path) and call its
// `transform` hook on every `.ts/.tsx/.js/.jsx` file under `<root>/src/`.
//
// This closes the dev-vs-build gap: without it, `oxide dev` compiles
// user code with sucrase only, while `oxide build` runs the plugin chain
// via the bundler's `transform_hook` — two paths that can diverge.
//
// Signature parity: the worker's `dispatchPluginCall` calls
// `fn.call(ctx, args)` where `args = { code, id }`. We do the same here
// so a plugin sees the same shape in dev and build.
let __devPluginCache = null; // { plugins: [{path, mod}] } | null
let __devPluginLoading = false;

async function loadDevPlugins() {
  if (__devPluginCache !== null) return __devPluginCache;
  if (__devPluginLoading) return null; // re-entrancy guard: a plugin transform importing another module
  if (!OXIDE_DEV || !OXIDE_ROOT) {
    __devPluginCache = { plugins: [] };
    return __devPluginCache;
  }
  __devPluginLoading = true;
  try {
    const registryPath = join(OXIDE_ROOT, '.oxide/dev-plugins.json');
    let entries = [];
    try {
      entries = JSON.parse(readFileSync(registryPath, 'utf8'));
    } catch {
      __devPluginCache = { plugins: [] };
      return __devPluginCache;
    }
    if (!Array.isArray(entries)) entries = [];
    const plugins = [];
    for (const entry of entries) {
      const path = entry && entry.path;
      if (typeof path !== 'string') continue;
      try {
        const mod = await import(fileUrlHref(path));
        const plugin = mod.default ?? mod;
        if (plugin && typeof plugin.transform === 'function') {
          plugins.push({ path, mod: plugin });
        }
      } catch (e) {
        process.stderr.write(
          '[oxide] plugin load failed for ' + path + ': ' + (e?.message ?? e) + '\n',
        );
      }
    }
    __devPluginCache = { plugins };
    return __devPluginCache;
  } finally {
    __devPluginLoading = false;
  }
}

async function runPluginTransforms(code, id) {
  const cache = await loadDevPlugins();
  if (!cache || cache.plugins.length === 0) return code;
  let out = code;
  for (const { path, mod } of cache.plugins) {
    try {
      const ctx = {
        warn: (m) => process.stderr.write('[plugin ' + path + '] ' + String(m) + '\n'),
        error: (m) => { throw new Error(String(m)); },
        resolve: async (spec) => spec,
      };
      // Hooks are positional (`transform(code, id)`), matching the build-time
      // worker. The old object-argument call passed `{code, id}` as `code`,
      // so a plugin's `code.replace(...)` threw or returned nothing — the
      // exact bug the build worker had.
      const result = await mod.transform.call(ctx, out, id);
      if (typeof result === 'string') {
        out = result;
      } else if (result && typeof result.code === 'string') {
        out = result.code;
      }
    } catch (e) {
      process.stderr.write(
        '[oxide] plugin transform failed for ' + path + ' on ' + id + ': ' +
          (e?.message ?? e) + '\n',
      );
    }
  }
  return out;
}

function compileTsx(source, path) {
  // Solid's JSX compiles to `ssr`/template calls, not React's `jsx()`
  // factories — `solid-jsx-oxc` (Rust/OXC, NAPI) is the compiler for it.
  // Its output keeps TS annotations, so a follow-up type-strip runs after.
  if (FRAMEWORK === 'solid') {
    if (solidJsxOxc) {
      let nativeFailed = false
      try {
        const out = solidJsxOxc.transform(source, {
          moduleName: '@solidjs/web',
          generate: 'ssr',
          hydratable: true,
          filename: path,
        })
        let js = typeof out === 'string' ? out : out.code
        // The alpha ignores `moduleName` and emits `solid-js/web`; Solid 2.0
        // moved the runtime to `@solidjs/web`. Rewrite the specifier.
        js = js.replaceAll('from "solid-js/web"', 'from "@solidjs/web"')
               .replaceAll("from 'solid-js/web'", "from '@solidjs/web'")
        if (sucrase) {
          js = sucrase.transform(js, {
            transforms: ['typescript'],
            production: true,
            filePath: path,
          }).code
        }
        return js
      } catch (e) {
        // The binding can be REQUIREABLE and still unusable: the package's
        // JS shim loads, then throws at transform time when the platform
        // `.node` binary is absent ("Native module not loaded"). Fall
        // through to the pure-JS babel fallback instead of failing SSR.
        nativeFailed = true
        if (!/native module|\.node|platform/i.test(String(e?.message ?? e))) {
          throw e
        }
        void nativeFailed
      }
    }
    // Platform fallback: `solid-jsx-oxc` ships per-platform NAPI binaries
    // and upstream has not published a linux-x64 build — a Solid app must
    // still SSR there. `babel-preset-solid` (a pure-JS dependency of the
    // Solid project itself) produces the same `ssr()` template output the
    // hydratable client expects. TS is stripped FIRST: babel cannot parse
    // TS annotations (no TS syntax plugin in the tree) while sucrase's
    // preserve-mode pass leaves the JSX verbatim for the preset.
    const compiler = loadSolidBabel(OXIDE_ROOT || null)
    sucrase = retryToolingFromRoot('sucrase', sucrase)
    if (compiler && sucrase) {
      // `jsxRuntime: 'preserve'` is load-bearing: sucrase's typescript-only
      // pass parses `<HmrTarget />` as a TS type assertion
      // (tsParseMaybeAssignWithoutJSX) and dies, while the jsx pass without
      // preserve would lower the JSX to React factory calls the preset can
      // no longer see. preserve = TS stripped, JSX left verbatim.
      const stripped = sucrase.transform(source, {
        transforms: ['typescript', 'jsx'],
        jsxRuntime: 'preserve',
        production: true,
        filePath: path,
      }).code
      return solidBabelTransform(compiler, stripped, path, {
        generate: 'ssr',
        hydratable: true,
        moduleName: '@solidjs/web',
      })
    }
  }
  sucrase = retryToolingFromRoot('sucrase', sucrase)
  if (!sucrase) return null
  const result = sucrase.transform(source, {
    transforms: ['typescript', 'jsx'],
    jsxRuntime: 'automatic',
    production: true,
    filePath: path,
  })
  return result.code
}

function compileVue(source, path) {
  vueSfc = retryToolingFromRoot('@vue/compiler-sfc', vueSfc)
  sucrase = retryToolingFromRoot('sucrase', sucrase)
  if (!vueSfc) return null
  const { descriptor, errors } = vueSfc.parse(source, { filename: path })
  if (errors && errors.length > 0) {
    throw new Error(`vue parse: ${errors[0].message ?? errors[0]}`)
  }
  // Short id — the compiler wants a stable per-file string for scoped ids.
  const shortId = Buffer.from(path).toString('base64').replace(/[^A-Za-z0-9]/g, '').slice(0, 8)
  const script = vueSfc.compileScript(descriptor, {
    id: shortId,
    inlineTemplate: true,
    templateOptions: { ssr: true },
  })
  // `compileScript` preserves TypeScript annotations (`lang="ts"` in the
  // `<script setup>` block). Node only strips types from sources it loads
  // off disk with a `.ts`/`.mts`/`.cts` extension — a `.vue` loader hook
  // must strip them itself, or the runtime hits "Unexpected token ':'".
  const ts = script.content
  if (sucrase) {
    return sucrase.transform(ts, {
      transforms: ['typescript'],
      production: true,
      filePath: path,
    }).code
  }
  return ts
}

function compileSvelte(source, path) {
  svelteCompiler = retryToolingFromRoot('svelte/compiler', svelteCompiler)
  sucrase = retryToolingFromRoot('sucrase', sucrase)
  if (!svelteCompiler) return null
  const compiled = svelteCompiler.compile(source, {
    filename: path,
    generate: 'ssr',
    css: 'injected',
  })
  const js = compiled?.js?.code ?? ''
  // Svelte 5 runs `<script lang="ts">` through its own type stripper when
  // it can find one, but without a preprocessor the types pass through.
  // Strip defensively — sucrase leaves plain JS untouched.
  if (sucrase) {
    try {
      return sucrase.transform(js, {
        transforms: ['typescript'],
        production: true,
        filePath: path,
      }).code
    } catch {
      return js
    }
  }
  return js
}

export async function load(url, context, nextLoad) {
  // SPEC-14: the resolve() hook appends `?v=<gen>` to component URLs for
  // HMR cache-busting. The extension checks below must use the BARE path —
  // `url.endsWith('.tsx')` on `page.tsx?v=35` is false.
  const queryAt = url.indexOf('?')
  const bareUrl = queryAt >= 0 ? url.slice(0, queryAt) : url
  // §1.4: `.module.css` needs its pre-computed class map. The client
  // `/@css/` path transforms via Rust lightningcss on demand; SSR cannot
  // (Node loader, no Rust callback). Both MUST produce identical mangled
  // names for hydration — so `oxide dev` pre-computes the map via the same
  // Rust backend, writes `.oxide/css-modules/<rel>.mjs`, and this loader
  // resolves the SSR import to that file.
  //
  // Plain `.css` remains a side-effect import: empty export, no SSR styling
  // (the client `<style data-oxide-css>` injection owns that, unchanged).
  if (bareUrl.endsWith('.css')) {
    if (bareUrl.endsWith('.module.css')) {
      // Convert the file:// URL to a real POSIX path BEFORE joining. Doing
      // path manipulation on the URL string and then path.join collapses
      // `///` to `/` (file:/Users/...), which readFile treats as a
      // relative path — ENOENT. fileURLToPath gives `/Users/...` and
      // everything downstream is a normal filesystem operation.
      try {
        // Normalize separators: on Windows fileURLToPath returns
        // backslashes, and the `/src/` split below (and the `__`
        // encoding the precompute writes) are POSIX-spelled. Without
        // this the lookup never matched and SSR always saw the empty
        // class map. `path.join` accepts forward slashes on Windows.
        const fullPath = fileURLToPath(bareUrl).replace(/\\/g, '/')
        const srcIdx = fullPath.lastIndexOf('/src/')
        if (srcIdx >= 0) {
          const rootDir = fullPath.slice(0, srcIdx)
          const relPath = fullPath.slice(srcIdx + '/src/'.length)
          const relEnc = relPath.replace(/\//g, '__')
          const precomputed = join(rootDir, '.oxide', 'css-modules', relEnc + '.mjs')
          const src = await readFile(precomputed, 'utf8')
          return { format: 'module', shortCircuit: true, source: src }
        }
      } catch {
        // No pre-computed map — fall through to empty (SSR sees no class).
        // A `.module.css` compiled by a build (`oxide build`) uses the
        // bundler's CssPlugin path and never reaches this loader; a
        // missing-file case is a fresh `oxide dev` before precompute ran.
      }
    }
    return { format: 'module', shortCircuit: true, source: 'export default "";' }
  }
  const isTsx = bareUrl.endsWith('.tsx') || bareUrl.endsWith('.jsx')
  const isVue = bareUrl.endsWith('.vue')
  const isSvelte = bareUrl.endsWith('.svelte')
  if (!isTsx && !isVue && !isSvelte) {
    return nextLoad(url, context)
  }
  const path = fileURLToPath(bareUrl)
  let source = await readFile(path, 'utf8')
  // SPEC-15-C: run the dev-time plugin transform on the RAW source (before
  // the framework compile) so a plugin sees the source a user authored —
  // same order as the bundler (`TransformHook` runs before Oxc passes).
  // Restricted to `<root>/src/` so a plugin never transforms framework
  // internals or node_modules.
  if (OXIDE_DEV && OXIDE_ROOT) {
    // Separator-normalized compare (Windows paths are `\`-spelled).
    const srcPrefix = OXIDE_ROOT.replace(/\\/g, '/').replace(/\/+$/, '') + '/src/'
    if (path.replace(/\\/g, '/').startsWith(srcPrefix)) {
      source = await runPluginTransforms(source, path)
    }
  }
  // §V2-F17 / hydration parity: the browser pipeline stamps
  // `data-ox-src="src/<rel>:<decl-line>"` on every top-level component's
  // first rendered element (Rust `inject_data_ox_src` in the dev-server
  // transform); the SSR pipeline compiled with sucrase and never saw the
  // stamp, so every stamped element hydrated against SSR HTML that lacked
  // the attribute. Apply the same rule here, on the source the user
  // authored (after plugin transforms, before the framework compile), so
  // both pipelines emit byte-identical attributes.
  //
  // Dev-only (`OXIDE_DEV`), `<root>/src/` only, `.server.` modules
  // excluded — the production lowering never stamps, so a stamped
  // prerender would CREATE the mismatch; and a `.server.` module renders
  // no JSX the browser would stamp. A missing parser, an unparseable
  // source, or a module with no stampable element returns null and the
  // source is served as-is (the no-vouch direction).
  if (OXIDE_DEV && OXIDE_ROOT) {
    const srcPrefix = OXIDE_ROOT.replace(/\\/g, '/').replace(/\/+$/, '') + '/src/'
    if (path.replace(/\\/g, '/').startsWith(srcPrefix) && !path.includes('.server.')) {
      const rel = 'src/' + path.slice(srcPrefix.length)
      const lang = isTsx
        ? (bareUrl.endsWith('.tsx') ? 'tsx' : 'jsx')
        : (isVue ? 'vue' : 'svelte')
      const stamped = injectDataOxSrc(source, lang, rel)
      if (stamped !== null) source = stamped
    }
  }
  let code
  if (isTsx) {
    code = compileTsx(source, path)
  } else if (isVue) {
    code = compileVue(source, path)
  } else {
    code = compileSvelte(source, path)
  }
  if (code == null) {
    // Compiler not installed; defer to the built-in loader.
    return nextLoad(url, context)
  }
  return {
    format: 'module',
    source: code,
    shortCircuit: true,
  }
}
