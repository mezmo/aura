import test from 'node:test';
import assert from 'node:assert/strict';
import { score } from './score.mjs';

const good = { partial: 'Checking Incident 1.', visible: 'Checking Incident 1.',
  restored: 'Checking Incident 1.', lateCompletion: false, finalHistory: 'Checking Incident 1.',
  sameConversation: true, before: 1, generation: 2, after: 2 };
test('preserved partial', () => assert.ok(score(good).checks.every(c => c.passed)));
for (const [name, change, description] of [
  ['Partial visible after Stop', { visible: '' }],
  ['Same conversation after reload', { sameConversation: false }],
  ['Partial restored', { restored: '' }],
  ['No completion', { restored: good.partial + ' Investigation complete.' }],
  ['No completion', { lateCompletion: true }, 'late ending visible only during observation'],
  ['No completion', { finalHistory: good.partial + ' Investigation complete.' }, 'late ending saved silently'],
  ['Partial restored', { finalHistory: '' }, 'partial disappears on second reload'],
  ['One generation across reload', { after: 3 }],
]) {
  test(description ?? name, () => assert.deepEqual(
    score({ ...good, ...change }).checks.filter(c => !c.passed).map(c => c.name), [name]
  ));
}
