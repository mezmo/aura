export function score({ partial, sameConversation, visible, restored, lateCompletion, finalHistory, before, generation, after }) {
  return { checks: [
    { name: 'Partial visible after Stop', passed: visible.includes(partial) },
    { name: 'Same conversation after reload', passed: sameConversation },
    { name: 'Partial restored', passed: restored.includes(partial) && finalHistory.includes(partial) },
    { name: 'No completion', passed: !lateCompletion && ![visible, restored, finalHistory].some(t => t.includes('Investigation complete.')) },
    { name: 'One generation across reload', passed: generation === before + 1 && after === generation },
  ] };
}
