#!/usr/bin/env node
import { readFileSync } from 'node:fs';
import { dirname, resolve } from 'node:path';
import { fileURLToPath } from 'node:url';
import { spawnSync } from 'node:child_process';

const scriptDir = dirname(fileURLToPath(import.meta.url));
const siteDir = resolve(scriptDir, '..');
const distDir = resolve(siteDir, 'dist');

const failures = [];
const checks = [];

function check(name, condition, detail = '') {
  if (condition) {
    checks.push(`PASS: ${name}`);
  } else {
    failures.push(`FAIL: ${name}${detail ? ` — ${detail}` : ''}`);
  }
}

function readDist(relPath) {
  return readFileSync(resolve(distDir, relPath), 'utf8');
}

function readReferencedCss(html) {
  const hrefs = [...html.matchAll(/<link[^>]+rel=["']stylesheet["'][^>]+href=["']([^"']+)["']/gi)].map((m) => m[1]);
  return hrefs.map((href) => {
    const clean = href.replace(/^\/offrig\//, '').replace(/^\//, '');
    return { href, css: readDist(clean) };
  });
}

const landingHtml = readDist('index.html');
const handbookHtml = readDist('handbook/index.html');
const handbookConfigHtml = readDist('handbook/configuration/index.html');
const landingCssBundle = readReferencedCss(landingHtml).map((f) => f.css).join('\n');
const handbookCssBundle = readReferencedCss(handbookHtml).map((f) => f.css).join('\n');
const searchComponentSrc = readFileSync(resolve(siteDir, 'src/components/Search.astro'), 'utf8');

// 1. Placeholder tokens preserved intact (escaped as &lt;...&gt;, zero bare tags, zero double-escaping)
for (const token of ['id', 'version', 'path', 'project']) {
  check(
    `placeholder &lt;${token}&gt; present in site/dist/index.html`,
    landingHtml.includes(`&lt;${token}&gt;`),
    `missing &lt;${token}&gt;`,
  );
  check(
    `zero bare <${token}> tag in site/dist/index.html`,
    !new RegExp(`<${token}(?:\\s|>)`, 'i').test(landingHtml),
    `found unescaped <${token}> tag`,
  );
  check(
    `zero double-escaped &amp;lt;${token}&amp;gt; in site/dist/index.html`,
    !landingHtml.includes(`&amp;lt;${token}&amp;gt;`),
    `found double-escaped &amp;lt;${token}&amp;gt;`,
  );
}

// 2. Multi-line hero CLI output preserves newlines & column alignment inside <pre> / white-space: pre
for (const label of ['Status code', 'Launch code', 'For agents code']) {
  const preRegex = new RegExp(
    `<pre[^>]*tabindex="0"[^>]*role="region"[^>]*aria-label="${label}"[^>]*><code>([\\s\\S]*?)<\\/code><\\/pre>`,
  );
  const match = landingHtml.match(preRegex);
  check(
    `hero preview "${label}" uses keyboard-focusable <pre><code>`,
    Boolean(match),
    'expected <pre tabindex="0" role="region"><code>...</code></pre>',
  );
  if (match) {
    check(
      `hero preview "${label}" preserves newlines inside <pre>`,
      match[1].includes('\n'),
      'newlines collapsed',
    );
  }
}

const statusTableExpected = [
  'GPU (x1)                                  VRAM   $/hr   stock',
  'NVIDIA RTX PRO 6000 Blackwell Server ...  96GB   2.09   Low',
  'NVIDIA A100-SXM4-80GB                     80GB   1.59   High',
].join('\n');
check(
  'hero Status CLI table preserves exact column alignment and newlines',
  landingHtml.includes(statusTableExpected),
  'column alignment or newlines altered',
);
check(
  'landing CSS includes white-space: pre for preview blocks',
  /white-space\s*:\s*pre\b/.test(landingCssBundle),
  'white-space: pre missing from built landing CSS',
);

// 3. Logo empty alt & decorative monogram aria-hidden
const logoTagMatch = handbookHtml.match(/<a[^>]*class="[^"]*site-title[^"]*"[^>]*>[\s\S]*?(<img\b[^>]*>)[\s\S]*?<\/a>/i);
check('handbook logo <img> found inside .site-title', Boolean(logoTagMatch));
if (logoTagMatch) {
  const imgTag = logoTagMatch[1];
  const hasEmptyAlt = /\balt=""(?:\s|>|\/)/i.test(imgTag) || /\balt(?=\s|>|\/)(?!=)/i.test(imgTag);
  const hasNonEmptyAlt = /\balt="[^"]+"/i.test(imgTag);
  check(
    'handbook logo <img> has empty alt="" (no duplicate title text)',
    hasEmptyAlt && !hasNonEmptyAlt,
    `logo img tag was: ${imgTag}`,
  );
}
check(
  'landing decorative monogram badge has aria-hidden="true"',
  /<span[^>]*aria-hidden="true"[^>]*>OR<\/span>/.test(landingHtml),
  'monogram badge missing aria-hidden="true"',
);

// 4. Footer link a11y, high-contrast --color-edge, >=24px target height, min-width: 0, focusable scrollable regions
const footerLinkMatch = landingHtml.match(/<a[^>]*href="https:\/\/github\.com\/mcp-tool-shop-org"[^>]*>/i);
check('footer author link present', Boolean(footerLinkMatch));
if (footerLinkMatch) {
  const tag = footerLinkMatch[0];
  check(
    'footer author link avoids inline style and has focus-visible ring + min-h-6',
    !/\bstyle=/i.test(tag) && tag.includes('focus-visible:ring-2') && tag.includes('min-h-6'),
    `footer link tag was: ${tag}`,
  );
}
check(
  'landing CSS defines high-contrast --color-edge (#71717a) and --color-edge-interactive (#71717a)',
  /--color-edge\s*:\s*#71717a\b/i.test(landingCssBundle) &&
    /--color-edge-interactive\s*:\s*#71717a\b/i.test(landingCssBundle),
  'expected #71717a for --color-edge and --color-edge-interactive',
);
check(
  'landing CSS sets min-width: 0 on grid children to prevent 320px overflow',
  /\.grid\s*>\s*\*\s*\{[^}]*min-width\s*:\s*0/.test(landingCssBundle),
  'missing .grid > * { min-width: 0 }',
);
check(
  'landing CSS enforces min-height: 24px on nav/footer links and copy buttons',
  /min-height\s*:\s*24px/.test(landingCssBundle),
  'missing min-height: 24px',
);
check(
  'DataTable has keyboard-focusable horizontal scroll wrapper',
  /<div[^>]*tabindex="0"[^>]*role="region"[^>]*aria-label="Tiers"[^>]*class="[^"]*overflow-x-auto[^"]*"/.test(landingHtml),
  'DataTable missing tabindex="0" role="region" overflow-x-auto wrapper',
);
check(
  'CodeCardGrid blocks have keyboard-focusable horizontal scroll <pre>',
  /<pre[^>]*tabindex="0"[^>]*role="region"[^>]*aria-label="Install code"[^>]*class="[^"]*overflow-x-auto[^"]*"/.test(
    landingHtml,
  ) &&
    /<pre[^>]*tabindex="0"[^>]*role="region"[^>]*aria-label="Give agents the side-car code"[^>]*class="[^"]*overflow-x-auto[^"]*"/.test(
      landingHtml,
    ),
  'CodeCardGrid missing tabindex="0" role="region" overflow-x-auto <pre>',
);

// 5. Starlight light-mode WCAG 2.2 AA contrast tokens + focus-visible + Expressive Code copy-button borders
const lightBlockMatch = handbookCssBundle.match(/:root\[data-theme=["']?light["']?\]\s*\{([^}]*)\}/i);
check(
  'handbook CSS defines :root[data-theme=light] override block',
  Boolean(lightBlockMatch),
  'missing :root[data-theme=light] in built handbook CSS',
);
if (lightBlockMatch) {
  const lightBlock = lightBlockMatch[1];
  check(
    'handbook light-mode defines WCAG AA cyan tokens (#ecfeff, #0e7490, #155e75)',
    /#ecfeff\b/i.test(lightBlock) && /#0e7490\b/i.test(lightBlock) && /#155e75\b/i.test(lightBlock),
    `light block was: ${lightBlock}`,
  );
}
check(
  'handbook CSS preserves dark-mode :root cyan tokens (#083344, #06b6d4, #67e8f9)',
  /#083344\b/i.test(handbookCssBundle) &&
    /#06b6d4\b/i.test(handbookCssBundle) &&
    /#67e8f9\b/i.test(handbookCssBundle),
  'missing dark-mode cyan tokens',
);
check(
  'handbook CSS defines visible :focus-visible outline and 3:1 Expressive Code copy button borders',
  /:focus-visible\s*\{[^}]*outline\s*:\s*2px\s+solid/i.test(handbookCssBundle) &&
    /\.expressive-code\s+\.copy\s+button/.test(handbookCssBundle) &&
    /--ec-frm-inlBtnBrd\s*:\s*#555962/i.test(handbookCssBundle),
  'missing focus-visible or Expressive Code copy-button border rules',
);
check(
  'handbook CSS defines >= 3:1 --ec-focusBrd in dark (#67e8f9) & light (#0e7490) and pre:focus-visible outline',
  /--ec-focusBrd\s*:\s*#67e8f9\b/i.test(handbookCssBundle) &&
    /--ec-focusBrd\s*:\s*#0e7490\b/i.test(handbookCssBundle) &&
    /pre:focus-visible/.test(handbookCssBundle),
  'missing --ec-focusBrd dark/light tokens or pre:focus-visible outline',
);
check(
  'handbook CSS defines >= 3:1 search borders (--sl-color-hairline) and >= 4.5:1 placeholder with opacity: 1',
  /--sl-color-hairline\s*:\s*#8c92a4\b/i.test(handbookCssBundle) &&
    /--sl-color-hairline\s*:\s*#686e7a\b/i.test(handbookCssBundle) &&
    /\.pagefind-ui__search-input::placeholder\s*\{[^}]*opacity\s*:\s*1\b/i.test(handbookCssBundle),
  'missing high-contrast search hairline or placeholder opacity: 1 rule',
);
check(
  'handbook CSS defines .sl-table-scroll keyboard scroll wrapper with inner table display: table',
  /\.sl-table-scroll\s*\{[^}]*overflow-x\s*:\s*auto\b/i.test(handbookCssBundle) &&
    /\.sl-table-scroll\s+table\s*\{[^}]*display\s*:\s*table\b/i.test(handbookCssBundle),
  'missing .sl-table-scroll overflow-x: auto or inner table display: table',
);
check(
  'handbook configuration page wraps tables in keyboard-focusable .sl-table-scroll regions',
  /<div\s+class="sl-table-scroll"\s+tabindex="0"\s+role="region"\s+aria-label="[^"]+">[\s\S]*?<table\b/i.test(
    handbookConfigHtml,
  ),
  'missing .sl-table-scroll wrapper around handbook table',
);
check(
  'handbook configuration page renders keyboard-focusable <pre tabindex="0" role="region" aria-label="..."> blocks',
  /<pre\b[^>]*\btabindex="0"[^>]*\brole="region"[^>]*\baria-label="[^"]+"/i.test(handbookConfigHtml) ||
    /<pre\b[^>]*\brole="region"[^>]*\btabindex="0"[^>]*\baria-label="[^"]+"/i.test(handbookConfigHtml),
  'missing focusable <pre> with tabindex="0" role="region" aria-label',
);
check(
  'Search.astro observes #starlight__search for .pagefind-ui__message live region with disconnectedCallback cleanup',
  searchComponentSrc.includes('MutationObserver') &&
    searchComponentSrc.includes('.pagefind-ui__message') &&
    searchComponentSrc.includes("setAttribute('role', 'status')") &&
    searchComponentSrc.includes("setAttribute('aria-live', 'polite')") &&
    searchComponentSrc.includes("setAttribute('aria-atomic', 'true')") &&
    searchComponentSrc.includes('disconnectedCallback()'),
  'Search.astro missing MutationObserver live-region attributes or disconnectedCallback cleanup',
);

// 6. npm audit --audit-level=moderate (covers moderate, high, critical) exits 0 with 0 vulnerabilities
const audit =
  process.platform === 'win32'
    ? spawnSync(process.env.ComSpec || 'cmd.exe', ['/d', '/s', '/c', 'npm audit --audit-level=moderate'], {
        cwd: siteDir,
        encoding: 'utf8',
      })
    : spawnSync('npm', ['audit', '--audit-level=moderate'], {
        cwd: siteDir,
        encoding: 'utf8',
      });
check(
  'npm audit --audit-level=moderate exits 0 with 0 vulnerabilities',
  audit.status === 0 && /found 0 vulnerabilities/i.test(`${audit.stdout}\n${audit.stderr}`),
  `exit=${audit.status} output=${(audit.stdout || audit.stderr || '').trim().slice(0, 300)}`,
);

for (const line of checks) {
  console.log(line);
}
if (failures.length > 0) {
  for (const line of failures) {
    console.error(line);
  }
  console.error(`\nverify-a11y: ${checks.length} passed, ${failures.length} failed.`);
  process.exit(1);
}

console.log(`\nverify-a11y: ALL ${checks.length} checks passed.`);
