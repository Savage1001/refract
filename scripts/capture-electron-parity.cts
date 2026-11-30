import assert = require('node:assert/strict');
import fs = require('node:fs/promises');
import path = require('node:path');
import fixture = require('../test/fixtures/headless-ui.cjs');
import versionFixture = require('../test/fixtures/parity-versions.cjs');
import type { Page } from 'playwright';

const desktop = { width: 1440, height: 900 };
const compact = { width: 900, height: 650 };
const workspaceText = ['.brand-home span', '#project-name', '.sidebar-label', '#file-search-input',
  '.file-tabs button', '#numbers', '#source', '.tree-image-thumbnail', '.outline-label', '.chat-title', '#chat-messages > strong',
  '#chat-input', '.model-trigger-label', '.model-trigger-options', '#compile'];
const pickerText = ['.model-trigger-label', '.model-trigger-options', '.model-panel', '.model-search input',
  '.model-group-title', '.model-row-name', '.model-row-source', '.model-shortcut', '.model-settings-heading h3',
  '.model-settings-model', '.model-effort', '.model-effort-default', '.model-speed button[aria-pressed=false]',
  '.model-speed button[aria-pressed=true]', '.model-done'];
const libraryText = ['.homepage-brand', '.project-header h1', '#import', '#new', '#search', '.table-head', '.project-label', '.project-date'];
const settingsText = ['#settings-title', '#settings-dialog label', '#codex-connection', '#update-track', '.settings-description', '#update-status', '.dialog-actions button'];
const typography = {
  'library-list': libraryText,
  'library-compact': libraryText,
  'library-grid': ['.homepage-brand', '.project-header h1', '#import', '#new', '.project-label', '.project-date'],
  settings: settingsText,
  'settings-compact': settingsText,
  workspace: workspaceText,
  'workspace-zoomed-pdf': ['.pdf-zoom-value', '.pdf-fit-controls button', '.pdf-page-frame'],
  'workspace-comments': ['#tool-comments', '#tool-body', '#tool-body input', '#tool-body textarea'],
  'workspace-project-info': ['#tool-info', '.tool-heading', '.project-facts dt', '.project-facts dd',
    '.fact-link', '.engine-setting select', '#engine-hint', '.engine-setting:has(#draft-mode)'],
  'workspace-logs': ['#tool-logs', '.tool-heading', '.log-summary', '.raw-output summary'],
  'workspace-logs-expanded': ['.tool-heading', '.log-summary', '.log-search', '.log-issues', '.log-wrap', '.tool-log'],
  'workspace-versions': ['#tool-versions', '.tool-heading', '.version-row > span', '.version-actions button', '.version-comparison summary'],
  'workspace-version-restore': ['#app-dialog', '#app-dialog h2', '#app-dialog-message', '#app-dialog .dialog-actions button'],
  'workspace-compact': workspaceText,
  'model-picker': pickerText,
  'model-picker-favorites': pickerText,
  'model-picker-search': pickerText,
  'assistant-math': ['.message.user', '.image-thumbnail img', '.formatted-response p', '.formatted-response ol',
    '.formatted-response blockquote', '.formatted-response math', '.formatted-response math[display=block]'],
  'assistant-image': ['#chat-image-dialog', '#chat-image-full', '#chat-image-close'],
} satisfies Record<string, string[]>;

interface CaptureConversation {
  sessionId: null;
  provider: 'codex';
  messages: { role: 'user' | 'assistant'; text: string; attachments?: { token: string; name: string }[] }[];
}

interface CaptureDocument {
  pdf: string;
  source: string;
  diagram: string;
  version: string;
  conversation: CaptureConversation;
  attachment: string;
}

async function captureTheme(output: string, theme: 'light' | 'dark', reference: CaptureDocument,
  channel: 'msedge' | 'chromium', compactOnly = false): Promise<void> {
  const { browser, page, errors } = await fixture.openHeadlessUi(theme, reference, {
    viewport: compactOnly ? compact : desktop,
    deviceScaleFactor: process.platform === 'darwin' ? 2 : 1,
    reducedMotion: 'reduce',
    channel,
    showScrollbars: true,
  });
  page.setDefaultTimeout(10_000);
  const project = page.getByRole('button', { name: 'Open Spectral methods for fluid dynamics', exact: true });
  const settings = page.getByRole('dialog', { name: 'Settings', exact: true });
  try {
    await project.waitFor();
    await capture(page, output, theme, compactOnly ? 'library-compact' : 'library-list');
    await page.locator('#grid-view').click();
    if (!compactOnly) await capture(page, output, theme, 'library-grid');

    await page.getByRole('button', { name: 'Settings', exact: true }).click();
    await settings.waitFor();
    await capture(page, output, theme, compactOnly ? 'settings-compact' : 'settings');
    await settings.getByRole('button', { name: 'Close', exact: true }).click();
    await settings.waitFor({ state: 'hidden' });

    await project.click();
    await page.mouse.move(0, 0);
    await page.locator('#workspace').waitFor({ state: 'visible' });
    await page.locator('#compile').filter({ hasText: /^Compiled$/ }).waitFor({ state: 'attached' });
    const imageRow = page.getByRole('button', { name: 'Open sections/diagram.svg', exact: true });
    const thumbnail = imageRow.locator('.tree-image-thumbnail');
    await thumbnail.waitFor({ state: 'visible' });
    const bounds = await thumbnail.boundingBox();
    assert.equal(bounds?.width, 32);
    assert.equal(bounds.height, 32);
    await imageRow.locator('.tree-file-icon').waitFor({ state: 'hidden' });
    if (compactOnly) {
      await capture(page, output, theme, 'workspace-compact');
      assert.deepEqual(errors, []);
      return;
    }
    await page.locator('.pdf-pages canvas[data-render-scale]').first().waitFor({ state: 'visible' });
    await page.locator('.pdf-text-layer').first().waitFor({ state: 'attached' });
    await capture(page, output, theme, 'workspace');

    await page.getByRole('button', { name: 'Zoom in compiled PDF' }).click();
    await page.waitForFunction(() => {
      const viewport = document.getElementById('pdf-area')!;
      return document.querySelector('.pdf-zoom-value')?.textContent === '125%'
        && viewport.scrollWidth > viewport.clientWidth
        && viewport.scrollHeight > viewport.clientHeight;
    });
    await page.mouse.move(0, 0);
    await capture(page, output, theme, 'workspace-zoomed-pdf');
    await page.getByRole('button', { name: 'Fit PDF to width' }).click();

    await page.locator('#tools').click();
    await page.locator('#tool-comments').click();
    await page.getByText('Clarify the assumptions before stating the main result.', { exact: true }).waitFor();
    await capture(page, output, theme, 'workspace-comments');
    await page.locator('#tool-info').click();
    assert.equal(await page.getByRole('combobox', { name: 'LaTeX engine' }).inputValue(), 'pdflatex');
    assert.equal(await page.getByRole('checkbox', { name: /Draft mode/ }).isChecked(), false);
    await page.mouse.move(0, 0);
    await capture(page, output, theme, 'workspace-project-info');
    await page.evaluate(dates => {
      const { store } = window as unknown as { store: Record<string, unknown> };
      const files = ['main.tex', 'sections/abstract.tex', 'sections/diagram.svg'];
      store.versionList = async () => [
        { id: 'version-current', created: dates.current, files },
        { id: 'version-1', created: dates.previous, files },
      ];
    }, versionFixture.versionDates);
    await page.locator('#tool-versions').click();
    const versionRows = page.locator('.version-row');
    await versionRows.nth(1).waitFor();
    assert.equal(await versionRows.count(), 2);
    await page.mouse.move(0, 0);
    await capture(page, output, theme, 'workspace-versions');
    await versionRows.nth(1).getByRole('button', { name: 'Restore project' }).click();
    const restoreDialog = page.getByRole('dialog', { name: 'Restore all project files from this version?' });
    await restoreDialog.waitFor();
    assert.equal(await restoreDialog.locator(':focus').textContent(), 'Cancel');
    await page.mouse.move(0, 0);
    await capture(page, output, theme, 'workspace-version-restore');
    await page.keyboard.press('Escape');
    await restoreDialog.waitFor({ state: 'hidden' });
    await page.locator('#tool-logs').click();
    await page.mouse.move(0, 0);
    await capture(page, output, theme, 'workspace-logs');
    await page.locator('.raw-output summary').click();
    await page.locator('.tool-log').getByText('Output written on main.pdf.', { exact: true }).waitFor();
    await page.mouse.move(0, 0);
    await capture(page, output, theme, 'workspace-logs-expanded');
    await page.locator('#tools').click();

    if (process.platform !== 'darwin') {
      await page.setViewportSize(compact);
      await capture(page, output, theme, 'workspace-compact');
    }
    await captureModelPicker(page, output, theme);
    await captureAssistantMath(page, output, theme, reference);
    assert.deepEqual(errors, []);
  } catch (error) {
    const diagnostics = errors.length ? ` Renderer errors: ${errors.join(' | ')}` : '';
    throw new Error(`Failed to capture the ${theme} reference screenshots.${diagnostics}`, { cause: error });
  } finally {
    await browser.close();
  }
}

async function captureModelPicker(page: Page, output: string, theme: 'light' | 'dark'): Promise<void> {
  await page.setViewportSize(desktop);
  await page.evaluate(() => {
    // The original captures show the signed-out state. Enable only the existing fake catalogs here.
    const { store } = window as unknown as {
      store: { discoverProviders: () => Promise<{ codex: boolean; opencode: boolean; codexMode: 'cli' }> };
    };
    store.discoverProviders = async () => ({ codex: true, opencode: true, codexMode: 'cli' });
    document.querySelector('#chat-provider')!.dispatchEvent(new Event('picker-retry-providers'));
  });
  const trigger = page.locator('.model-trigger').filter({ hasText: 'Research model' });
  const panel = page.getByRole('dialog', { name: 'Choose a model', exact: true });
  const search = panel.getByRole('searchbox', { name: 'Search models', exact: true });
  const codexScope = panel.getByRole('button', { name: 'Codex models', exact: true });
  const openCodeScope = panel.getByRole('button', { name: 'OpenCode models', exact: true });
  const favoritesScope = panel.getByRole('button', { name: 'Favorite models', exact: true });
  const addFavorite = panel.getByRole('button', { name: 'Add Research model to favorites', exact: true });
  const model = panel.getByRole('button', { name: 'Research model', exact: true });

  await trigger.click();
  await panel.getByRole('radio', { name: 'Low', exact: true, checked: true }).waitFor();
  await model.waitFor();
  assert.equal(await codexScope.getAttribute('aria-pressed'), 'true');
  assert.equal(await search.inputValue(), '');
  await page.mouse.move(0, 0);
  await capture(page, output, theme, 'model-picker');

  await addFavorite.click();
  await openCodeScope.click();
  await addFavorite.click();
  await favoritesScope.click();
  assert.equal(await favoritesScope.getAttribute('aria-pressed'), 'true');
  assert.equal(await model.count(), 2);
  await page.mouse.move(0, 0);
  await capture(page, output, theme, 'model-picker-favorites');

  await search.fill('research model');
  await favoritesScope.waitFor({ state: 'hidden' });
  assert.equal(await model.count(), 2);
  await capture(page, output, theme, 'model-picker-search');
}

async function captureAssistantMath(page: Page, output: string, theme: string, reference: CaptureDocument): Promise<void> {
  await page.keyboard.press('Escape');
  await page.evaluate(({ chat, attachment }) => {
    const { store } = window as unknown as { store: {
      chatLoad: () => Promise<CaptureConversation>;
      chatImagePreview: () => Promise<string>;
    } };
    store.chatLoad = async () => ({ ...chat, sessionId: null });
    store.chatImagePreview = async () => `data:image/png;base64,${attachment}`;
  }, { chat: reference.conversation, attachment: reference.attachment });
  await page.locator('#chats-tab').click();
  await page.getByRole('button', { name: 'Research conversation', exact: true }).click();
  const reply = page.locator('.message.assistant .formatted-response');
  await reply.locator('blockquote math[display=block]').waitFor();
  assert.equal(await reply.locator('math').count(), 6);
  assert.equal(await reply.locator('ol').getAttribute('start'), '4');
  assert.equal(await reply.locator('code').textContent(), '$e_n$');
  const preview = page.getByRole('button', { name: 'Preview Refract.png', exact: true });
  const image = preview.locator('img');
  await image.evaluate(element => (element as HTMLImageElement).decode());
  const bounds = await image.boundingBox();
  assert.equal(bounds?.width, 90);
  assert.equal(bounds.height, 64);
  await page.locator('#files-tab').click();
  await page.mouse.move(0, 0);
  await capture(page, output, theme, 'assistant-math');
  await preview.click();
  const dialog = page.getByRole('dialog', { name: 'Image preview', exact: true });
  await dialog.waitFor();
  await dialog.locator('img').evaluate(element => (element as HTMLImageElement).decode());
  await page.mouse.move(0, 0);
  await capture(page, output, theme, 'assistant-image');
  await page.keyboard.press('Escape');
  await dialog.waitFor({ state: 'hidden' });
}

async function capture(page: Page, output: string, theme: string, screen: keyof typeof typography): Promise<void> {
  const samples = await page.evaluate(async selectors => {
    await document.fonts.ready;
    return selectors.flatMap(selector => {
      const element = Array.from(document.querySelectorAll(selector)).find(node => node.getClientRects().length > 0);
      if (!element) return [];
      const { fontFamily, fontSize, fontWeight, fontStyle, lineHeight, letterSpacing, color } = getComputedStyle(element);
      return [{ selector, fontFamily, fontSize, fontWeight, fontStyle, lineHeight, letterSpacing, color,
        bounds: element.getBoundingClientRect().toJSON() as Pick<DOMRectReadOnly, 'x' | 'y' | 'width' | 'height'> }];
    });
  }, typography[screen]);
  const filename = path.join(output, `${theme}-${screen}`);
  await Promise.all([
    fs.writeFile(`${filename}.json`, `${JSON.stringify(samples, null, 2)}\n`),
    page.screenshot({ path: `${filename}.png`, animations: 'disabled', caret: 'hide', scale: process.platform === 'darwin' ? 'device' : 'css' }),
  ]);
}

async function main(): Promise<void> {
  const output = process.argv[2];
  const browser = process.argv[3];
  if (!output || (browser !== undefined && browser !== '--chromium')) {
    throw new Error('Pass an output folder for the screenshots, followed by optional --chromium.');
  }
  const documentsDir = path.resolve(__dirname, '../../test/fixtures');
  const [source, pdf, diagram, manifest, conversation, attachment] = await Promise.all([
    fs.readFile(path.join(documentsDir, 'parity-document.tex'), 'utf8'),
    fs.readFile(path.join(documentsDir, 'parity-document.pdf.b64'), 'ascii'),
    fs.readFile(path.join(documentsDir, 'parity-document.svg'), 'utf8'),
    fs.readFile(path.resolve(__dirname, '../../package.json'), 'utf8'),
    fs.readFile(path.join(documentsDir, 'parity-conversation.json'), 'utf8'),
    fs.readFile(path.resolve(__dirname, '../../resources/logo.png'), 'base64'),
  ]);
  const metadata = JSON.parse(manifest) as { version?: unknown };
  assert.equal(typeof metadata.version, 'string', 'Expected the Refract version in package.json');
  const document = { source: source.replace(/\r\n/g, '\n'), pdf: pdf.replace(/\s+/g, ''), diagram, version: metadata.version as string,
    conversation: JSON.parse(conversation) as CaptureConversation, attachment };
  await fs.mkdir(output, { recursive: true });
  const channel = browser === '--chromium' ? 'chromium' : 'msedge';
  for (const theme of ['light', 'dark'] as const) {
    await captureTheme(output, theme, document, channel);
    // A fresh viewport avoids repeated tiles in the Retina workspace capture after resizing Chromium.
    if (process.platform === 'darwin') await captureTheme(output, theme, document, channel, true);
  }
}

void main().catch(error => {
  console.error(error);
  process.exitCode = 1;
});
