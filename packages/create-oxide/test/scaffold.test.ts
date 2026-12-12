// create-oxide tests (spec §19.2): scaffolds every framework×shape combo,
// refuses non-empty dirs, emitted config matches §14.1 keys.
import { test } from 'node:test';
import assert from 'node:assert/strict';
import { mkdir, mkdtemp, readFile, readdir, writeFile, rm } from 'node:fs/promises';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import {
  FRAMEWORKS,
  SHAPES,
  scaffold,
  configTs,
  pageServerTs,
  main,
  parseArgs,
  tokenize,
  packageJson,
  isInsidePnpmWorkspace,
  FRAMEWORK_RUNTIME_DEPS,
  tsconfigJson,
  gitignore,
} from '../src/cli.ts';

test('scaffolds every framework × shape combo with required files', async () => {
  const base = await mkdtemp(join(tmpdir(), 'oxide-create-'));
  try {
    for (const fw of FRAMEWORKS) {
      for (const shape of SHAPES) {
        const dir = join(base, `${fw}-${shape}`);
        const files = await scaffold(shape, fw, dir);
        // SPEC-19.2: shape-specific extras — minimal=8 (the base set +
        // tsconfig.json + .gitignore), blog=10, dashboard=10, storefront=10.
        // Solid adds a 9th/11th file: the .npmrc carrying
        // legacy-peer-deps for babel-preset-solid's solid-js ^1 peer.
        const expectedFiles =
          (shape === 'minimal' ? 8 : 10) + (fw === 'solid' ? 1 : 0);
        assert.equal(
          files.length,
          expectedFiles,
          `${fw}/${shape}: ${expectedFiles} files`,
        );
        const pkg = JSON.parse(await readFile(join(dir, 'package.json'), 'utf8'));
        assert.equal(pkg.scripts.dev, 'oxide dev');
        assert.equal(pkg.scripts.build, 'oxide build');
        assert.equal(pkg.scripts.start, 'oxide start');
        assert.ok(pkg.dependencies[`@oxide-fw/${fw}`]);
        // P0-3: the released version is 0.1.0 — pinning anything else makes
        // `npm install` fail on a fresh machine. Inside the monorepo the
        // scaffold uses workspace:* instead; the published mode is the
        // DEFAULT (no workspace above the target dir — BUG-PWD: detection
        // comes from the output directory, never the caller's PWD env var,
        // which does not track process.chdir()).
        const publishedPkg = JSON.parse(packageJson(fw));
        assert.equal(publishedPkg.dependencies['@oxide-fw/core'], '0.1.0');
        assert.equal(publishedPkg.dependencies[`@oxide-fw/${fw}`], '0.1.0');
        // P0-3: the framework runtime must be a real dependency, not an
        // optional peer nobody installs.
        for (const [runtime, range] of Object.entries(FRAMEWORK_RUNTIME_DEPS[fw])) {
          assert.equal(pkg.dependencies[runtime], range, `${fw} installs ${runtime}`);
        }
        // P0-3: tsconfig + .gitignore exist.
        await readFile(join(dir, 'tsconfig.json'), 'utf8');
        await readFile(join(dir, '.gitignore'), 'utf8');
        const cfg = await readFile(join(dir, 'oxide.config.ts'), 'utf8');
        for (const key of ['framework:', 'routes:', 'server:', 'render:', 'adapter:', 'build:']) {
          assert.ok(cfg.includes(key), `${fw}/${shape} config has ${key}`);
        }
        assert.ok(cfg.includes(`render: { default: 'auto' }`));
        const server = await readFile(join(dir, 'src', 'routes', 'page.server.ts'), 'utf8');
        assert.ok(server.includes('defineLoad'));
        assert.ok(server.includes('defer('), 'deferred data per §7.1');
        if (shape === 'dashboard') assert.ok(server.includes('defineAction'));
        if (shape === 'blog' || shape === 'storefront') {
          assert.ok(server.includes("render: 'isr'"));
          assert.ok(server.includes('tags: ['));
        }
        const ext = fw === 'vue' ? 'vue' : fw === 'svelte' ? 'svelte' : 'tsx';
        await readFile(join(dir, 'src', 'routes', `layout.${ext}`), 'utf8');
        await readFile(join(dir, 'src', 'routes', `page.${ext}`), 'utf8');
      }
    }
  } finally {
    await rm(base, { recursive: true, force: true });
  }
});

test('shape-specific extra routes are real files with shape-specific loaders', async () => {
  const base = await mkdtemp(join(tmpdir(), 'oxide-shape-extras-'));
  try {
    // blog → blog/[slug] with ISR + generateParams
    const blogDir = join(base, 'blog');
    await scaffold('blog', 'react', blogDir);
    const blogServer = await readFile(
      join(blogDir, 'src', 'routes', 'blog', '[slug]', 'page.server.ts'),
      'utf8',
    );
    assert.ok(blogServer.includes('generateParams'), 'blog has generateParams');
    assert.ok(blogServer.includes("render: 'isr'"), 'blog is ISR');
    const blogPage = await readFile(
      join(blogDir, 'src', 'routes', 'blog', '[slug]', 'page.tsx'),
      'utf8',
    );
    assert.ok(blogPage.includes('Post'), 'blog page exists and is titled Post');

    // dashboard → dashboard/ with actions
    const dashDir = join(base, 'dashboard');
    await scaffold('dashboard', 'react', dashDir);
    const dashServer = await readFile(
      join(dashDir, 'src', 'routes', 'dashboard', 'page.server.ts'),
      'utf8',
    );
    assert.ok(dashServer.includes('defineAction'), 'dashboard has actions');
    assert.ok(dashServer.includes('locals.session'), 'dashboard reads session');

    // storefront → products/[id] with ISR + generateParams
    const storeDir = join(base, 'storefront');
    await scaffold('storefront', 'react', storeDir);
    const storeServer = await readFile(
      join(storeDir, 'src', 'routes', 'products', '[id]', 'page.server.ts'),
      'utf8',
    );
    assert.ok(storeServer.includes('generateParams'), 'storefront has generateParams');
    assert.ok(storeServer.includes("tags: ['products']"), 'storefront is tagged');

    // minimal → no extras
    const minDir = join(base, 'minimal');
    await scaffold('minimal', 'react', minDir);
    const minEntries = await readdir(join(minDir, 'src', 'routes'));
    assert.equal(minEntries.length, 3, 'minimal has 3 route entries (layout, page, page.server)');
  } finally {
    await rm(base, { recursive: true, force: true });
  }
});


test('refuses to scaffold into a non-empty directory (exit 3)', async () => {
  const dir = await mkdtemp(join(tmpdir(), 'oxide-create-occupied-'));
  try {
    await writeFile(join(dir, 'keep.txt'), 'x');
    await assert.rejects(() => scaffold('minimal', 'react', dir), /non-empty/);
    const code = await main(['minimal', 'react', dir]);
    assert.equal(code, 3);
  } finally {
    await rm(dir, { recursive: true, force: true });
  }
});

test('unknown framework/template fail fast with helpful message', async () => {
  await assert.rejects(() => scaffold('minimal', 'angular', '/tmp/never-oxide'), /unknown framework/);
  await assert.rejects(() => scaffold('hackernews', 'react', '/tmp/never-oxide'), /unknown template/);
});

test('config helpers are deterministic and per-framework', () => {
  const react = configTs('react', 'minimal');
  const vue = configTs('vue', 'minimal');
  assert.ok(react.includes("@oxide-fw/react") && react.includes("react({ ssr: 'real' })"));
  assert.ok(vue.includes("@oxide-fw/vue") && vue.includes("vue({ ssr: 'real' })"));
  assert.equal(react, configTs('react', 'minimal'));
  assert.ok(configTs('react', 'storefront').includes("images: { formats: ['avif', 'webp']"));
  assert.ok(configTs('react', 'dashboard').includes("security: { csp: 'strict'"));
  assert.ok(pageServerTs('blog').includes('revalidate: 60'));
});

test('cli main prints files and returns 0 on success', async () => {
  const dir = await mkdtemp(join(tmpdir(), 'oxide-create-main-'));
  try {
    const code = await main(['minimal', 'solid', dir]);
    assert.equal(code, 0);
    const entries = await readdir(dir);
    assert.ok(entries.includes('oxide.config.ts'));
  } finally {
    await rm(dir, { recursive: true, force: true });
  }
});

test('emitted config uses the nested l0 shape (CacheConfig is deny_unknown_fields)', () => {
  const blog = configTs('react', 'blog')
  assert.ok(!/l0MaxSize/.test(blog), 'no flat l0MaxSize — CacheConfig rejects it')
  assert.ok(/l0:\s*\{\s*maxSize:/.test(blog), 'nested l0.maxSize present')
  const dashboard = configTs('react', 'dashboard')
  assert.ok(!/l0MaxSize/.test(dashboard))
  assert.ok(/l0:\s*\{\s*maxSize:/.test(dashboard))
  const storefront = configTs('react', 'storefront')
  assert.ok(!/l0MaxSize/.test(storefront))
  assert.ok(/l0:\s*\{\s*maxSize:/.test(storefront))
})

test('emitted framework call opts into real SSR', () => {
  for (const fw of ['react', 'vue', 'svelte', 'solid'] as const) {
    const cfg = configTs(fw, 'minimal')
    assert.ok(cfg.includes(`${fw}({ ssr: 'real' })`), `${fw} opts into real SSR`)
  }
})

// -------- P0-2: real flag parsing (README quick-start must actually work)

test('README quick-start parses: my-app --framework react --template blog', () => {
  const p = parseArgs(['my-app', '--framework', 'react', '--template', 'blog']);
  assert.equal(p.dir, 'my-app');
  assert.equal(p.framework, 'react');
  assert.equal(p.template, 'blog');
});

test('README quick-start parses with = style and short flags', () => {
  const p1 = parseArgs(['my-app', '--framework=solid', '--template=storefront']);
  assert.equal(p1.dir, 'my-app');
  assert.equal(p1.framework, 'solid');
  assert.equal(p1.template, 'storefront');
  const p2 = parseArgs(['-f', 'vue', '-t', 'minimal', '-d', 'app-dir']);
  assert.equal(p2.framework, 'vue');
  assert.equal(p2.template, 'minimal');
  assert.equal(p2.dir, 'app-dir');
});

test('bare project name parses (defaults for flags when provided via legacy positionals)', () => {
  // Legacy order still honoured: [template, framework, dir]
  const legacy = parseArgs(['minimal', 'react', 'somewhere']);
  assert.equal(legacy.template, 'minimal');
  assert.equal(legacy.framework, 'react');
  assert.equal(legacy.dir, 'somewhere');
});

test('missing flags fall back to sensible defaults; invalid values error', () => {
  const bare = parseArgs(['my-app']);
  assert.equal(bare.dir, 'my-app');
  assert.equal(bare.framework, 'react');
  assert.equal(bare.template, 'minimal');
  const half = parseArgs(['my-app', '--framework', 'svelte']);
  assert.equal(half.framework, 'svelte');
  assert.equal(half.template, 'minimal');
  assert.throws(() => parseArgs(['my-app', '--framework', 'angular', '--template', 'blog']), /unknown framework/);
  assert.throws(() => parseArgs(['my-app', '--framework', 'react', '--template', 'hackernews']), /unknown template/);
});

test('unknown flags and values fail fast', () => {
  assert.throws(() => parseArgs(['my-app', '--framework', 'angular', '--template', 'blog']), /unknown framework/);
  assert.throws(() => parseArgs(['my-app', '--nope']), /unknown option/);
  assert.throws(() => parseArgs(['my-app', '--framework']), /requires a value/);
});

test('help and version flags parse', () => {
  assert.equal(parseArgs(['--help']).help, true);
  assert.equal(parseArgs(['-h']).help, true);
  assert.equal(parseArgs(['--version']).version, true);
});

test('the pre-fix misparse is gone: my-app is a directory, not a template', () => {
  // Before the fix, `my-app --framework react --template blog` was read as
  // [template, framework, dir] → template="my-app" → exit 2.
  const p = parseArgs(['my-app', '-f', 'svelte', '-t', 'blog']);
  assert.equal(p.dir, 'my-app');
  assert.notEqual(p.template, 'my-app');
});

test('main() handles the README quick-start end to end (exit 0)', async () => {
  const dir = await mkdtemp(join(tmpdir(), 'oxide-create-flags-'));
  const savedCwd = process.cwd();
  process.chdir(dir);
  try {
    const code = await main(['my-app', '--framework', 'react', '--template', 'blog']);
    assert.equal(code, 0);
    const app = join(dir, 'my-app');
    const entries = await readdir(app);
    assert.ok(entries.includes('tsconfig.json'));
    assert.ok(entries.includes('.gitignore'));
    const pkg = JSON.parse(await readFile(join(app, 'package.json'), 'utf8'));
    // BUG-PWD: a tmpdir scaffold is OUTSIDE any pnpm workspace, so the deps
    // pin the published version — regardless of the PWD env var this test
    // process inherited (the old assertion read `PWD`, so this test passed
    // only when the suite was launched from a `packages/` path).
    assert.equal(pkg.dependencies['@oxide-fw/react'], '0.1.0');
    assert.equal(pkg.dependencies['react'], '^19.0.0');
  } finally {
    process.chdir(savedCwd);
    await rm(dir, { recursive: true, force: true });
  }
});

test('scaffolding inside a pnpm workspace pins workspace:* (BUG-PWD regression)', async () => {
  const base = await mkdtemp(join(tmpdir(), 'oxide-create-ws-'));
  try {
    // The workspace marker sits ABOVE the scaffold target, exactly like the
    // oxide monorepo layout (repo root → packages/<name>). Detection must
    // find it from the OUTPUT dir — no PWD coupling.
    await writeFile(join(base, 'pnpm-workspace.yaml'), 'packages:\n  - packages/*\n');
    const dir = join(base, 'packages', 'new-starter');
    const files = await scaffold('minimal', 'vue', dir);
    assert.ok(files.length > 0);
    const pkg = JSON.parse(await readFile(join(dir, 'package.json'), 'utf8'));
    assert.equal(pkg.dependencies['@oxide-fw/core'], 'workspace:*');
    assert.equal(pkg.dependencies['@oxide-fw/vue'], 'workspace:*');
    assert.equal(pkg.dependencies['@oxide-fw/cli'], 'workspace:*');
    // The framework runtime keeps its real semver range either way.
    assert.equal(pkg.dependencies['vue'], '^3.6.0-rc.11');
  } finally {
    await rm(base, { recursive: true, force: true });
  }
});

test('isInsidePnpmWorkspace walks up and stops at the root', async () => {
  const base = await mkdtemp(join(tmpdir(), 'oxide-create-wsdetect-'));
  try {
    assert.equal(isInsidePnpmWorkspace(base), false, 'no marker → not a workspace');
    await writeFile(join(base, 'pnpm-workspace.yaml'), 'packages:\n  - packages/*\n');
    assert.equal(isInsidePnpmWorkspace(base), true, 'marker at the dir itself');
    const nested = join(base, 'a', 'b', 'c');
    await mkdir(nested, { recursive: true });
    await writeFile(join(nested, 'keep.txt'), 'x');
    assert.equal(isInsidePnpmWorkspace(nested), true, 'marker found N levels up');
  } finally {
    await rm(base, { recursive: true, force: true });
  }
});

test('tsconfig adapts jsx settings per framework', () => {
  assert.ok(tsconfigJson('react').includes('"jsx": "react-jsx"'));
  assert.ok(tsconfigJson('solid').includes('"jsxImportSource": "solid-js"'));
  assert.ok(tsconfigJson('vue').includes('"jsx": "preserve"'));
  assert.ok(gitignore().includes('dist/'));
  assert.ok(gitignore().includes('node_modules/'));
});

