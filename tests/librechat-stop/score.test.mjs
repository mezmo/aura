import test from 'node:test';
import assert from 'node:assert/strict';
import { score } from './score.mjs';

const good = { partial: 'Checking Incident 1.', visible: 'Checking Incident 1.',
  restored: 'Checking Incident 1.', sameConversation: true, before: 1, generation: 2, after: 2 };
test('preserved partial', () => assert.ok(score(good).checks.every(c => c.passed)));
for (const [name, change] of [
  ['Partial visible after Stop', { visible: '' }],
  ['Same conversation after reload', { sameConversation: false }],
  ['Partial restored', { restored: '' }],
  ['No completion', { restored: good.partial + ' Investigation complete.' }],
  ['One generation across reload', { after: 3 }],
]) {
  test(name, () => assert.deepEqual(
    score({ ...good, ...change }).checks.filter(c => !c.passed).map(c => c.name), [name]
  ));
}
