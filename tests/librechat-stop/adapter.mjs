import { execFileSync } from 'node:child_process';
import { randomUUID } from 'node:crypto';
import { score } from './score.mjs';
import { chromium, errors } from 'playwright';

const stats = () => JSON.parse(execFileSync('docker', [
  'compose', 'exec', '-T', 'aura', 'node', '-e',
  "fetch('http://localhost:8080/stats').then(r=>r.json()).then(x=>console.log(JSON.stringify(x)))",
]).toString().trim());

export default async function create() {
  const base = process.env.TEST_URL;
  if (!/^http:\/\/127\.0\.0\.1:\d+$/.test(base)) throw Error('Run via run.sh');
  const browser = await chromium.launch();
  return {
    name: 'AURA quickstart',
    scenarios: ['cancellation.saved-partial'],
    metadata: async () => ({ client: process.env.CLIENT_IMAGE, scripted: true }),
    close: () => browser.close(),
    async run() {
      const context = await browser.newContext();
      const page = await context.newPage();
      page.setDefaultTimeout(15000);
      const id = randomUUID();
      const email = id + '@example.test';
      const password = randomUUID() + 'Ab1!';
      const input = page.getByRole('textbox', { name: 'Message input' });
      const messages = page.getByTestId('messages-view');
      const stop = page.getByRole('button', { name: 'Stop generating', exact: true });
      const prompt = 'Incident ' + id;
      const partial = 'Checking ' + prompt + '.';
      try {
        await page.goto(base + '/register');
        await page.getByLabel('Full name').fill('Synthetic Tester');
        await page.getByLabel('Email', { exact: true }).fill(email);
        await page.getByTestId('password').fill(password);
        await page.getByTestId('confirm_password').fill(password);
        await page.getByLabel('Submit registration').click();
        await page.waitForURL('**/login**');
        await page.getByLabel('Email', { exact: true }).fill(email);
        await page.getByLabel('Password', { exact: true }).fill(password);
        await page.getByTestId('login-button').click();
        await input.waitFor();
        const { calls: before, endingDelayMs } = stats();
        await input.fill(prompt);
        await input.press('Enter');
        await messages.getByText(partial, { exact: true }).first().waitFor();
        await stop.click({ timeout: 5000 });
        await stop.waitFor({ state: 'hidden' });
        await page.waitForURL(/\/c\/(?!new)[\w-]+$/);
        const url = page.url();
        const visible = await messages.innerText();
        const generation = stats().calls;
        const reload = async () => {
          await page.reload();
          await input.waitFor();
          await messages.getByText(prompt, { exact: true }).first().waitFor();
          return messages.innerText();
        };
        const restored = await reload();
        const sameConversation = page.url() === url;

        // Watch for a late ending, then reload again to catch silent writes.
        let lateCompletion = false;
        try {
          await messages.getByText('Investigation complete.').first().waitFor({
            state: 'visible', timeout: endingDelayMs + 1000,
          });
          lateCompletion = true;
        } catch (error) {
          if (!(error instanceof errors.TimeoutError)) throw error;
        }
        const finalHistory = await reload();
        return score({ partial, sameConversation: sameConversation && page.url() === url,
          visible, restored, lateCompletion, finalHistory, before, generation, after: stats().calls });
      } finally {
        await context.close();
      }
    },
  };
}
