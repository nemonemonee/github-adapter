"""Regression checks of the actual worker process. Standard library, no network."""
import json
import select
import subprocess
import sys
import unittest

from demo import answer, catalog, command, line, lookup, prompt, run


class Worker(unittest.TestCase):
    def setUp(self):
        self.cards = catalog()
        self.body = prompt('check')
        self.events = lookup('check')
        self.items = self.events[-1]['response']['output']

    def exchange(self, expected=0, *, seal=True):
        code, rows = run(CMD, self.cards, self.body, self.events, end=seal)
        self.assertEqual(code, expected)
        terminals = [e for e in rows if e.get('type') in ('response.completed', 'response.incomplete')]
        if code == 0:
            self.assertEqual(terminals, [rows[-1]])
            self.assertFalse(rows[-1]['response']['store'])
        else:
            self.assertEqual(terminals, [])
        if code == 1:
            self.assertEqual(rows, [])
        return rows

    def test_dispatch_preserves_nested_objects(self):
        self.body['metadata'] = {'store': True, 'previous_response_id': 'opaque', 'key': '\\"]},🌦'}
        self.cards['data'][0]['capabilities']['supports']['parallel_tool_calls'] = False
        request = self.exchange()[0]
        expected = dict(self.body, parallel_tool_calls=False, max_output_tokens=1000,
                        include=['reasoning.encrypted_content'])
        del expected['store']
        self.assertEqual(request, expected)

    def test_rejected_before_dispatch(self):
        for override in [{'previous_response_id': 'not-local'}, {'store': True},
                         {'service_tier': 'priority'}, {'reasoning': {'effort': 'ultra'}},
                         {'tool_choice': 'required', 'tools': [{'type': 'image_generation'}]}]:
            with self.subTest(override=override):
                self.body = dict(prompt('check'), **override)
                self.exchange(1)
        for alias in ['MAI-fixture', 'codex-auto-review']:
            with self.subTest(alias=alias):
                self.body = dict(prompt('check'), model=alias)
                self.cards['data'][0]['id'] = alias
                self.exchange(1)

    def test_receipt_and_exactly_one_call(self):
        repeated = {'type': 'response.output_item.done', 'item': self.items[2], 'output_index': 2}
        self.events[-1:-1] = [repeated, repeated]
        for receipt in [None, 'newer']:
            self.items[0]['encrypted_content'] = receipt
            rows = self.exchange()
            self.assertFalse(any(e.get('type') == 'response.output_item.done' for e in rows))
            output = rows[-1]['response']['output']
            self.assertEqual(output[0]['encrypted_content'], receipt or 'opaque-check')
            self.assertEqual([i['call_id'] for i in output if 'call_id' in i], ['call-check'])

    def test_duplicate_tool_id_under_another_item(self):
        self.items.append(dict(self.items[2], id='another'))
        self.exchange(3)

    def test_snapshot_and_terminal_must_agree(self):
        self.items[1]['content'][0]['text'] = 'different'
        self.exchange(3)
        self.events = lookup('check')
        self.events[-1]['response']['output'] = []
        self.exchange(3)

    def test_status_is_not_transport_failure(self):
        self.events[-1]['type'] = 'response.incomplete'
        self.events[-1]['response']['status'] = 'incomplete'
        self.exchange()
        self.exchange(2, seal=False)
        self.events.append(self.events[-1])
        self.exchange(3)

    def test_answer_keeps_what_was_announced(self):
        reason, message, call = self.items
        created, final = self.events[0], self.events[-1]
        refusal = dict(message, content=[{'type': 'refusal', 'refusal': 'Yes.'}])
        thought = dict(reason, summary=[{'type': 'summary_text', 'text': 'Yes.'}])
        text = {'item_id': 'msg', 'output_index': 0, 'content_index': 0}
        for name, live, output in [
            ('renamed tool', [{'type': 'response.output_item.added', 'output_index': 0,
                               'item': dict(call, name='other', arguments='')}], [call]),
            ('missing item', [dict(created, response=dict(created['response'], output=[message]))], []),
            ('changed refusal', [dict(text, type='response.refusal.delta', delta='No.')], [refusal]),
            ('changed reasoning', [{'type': 'response.reasoning_summary_text.delta', 'item_id': 'rs',
                                    'output_index': 0, 'summary_index': 0, 'delta': 'No.'}], [thought]),
            ('reported failure', [{'type': 'response.failed', 'response': created['response']}], [call]),
            ('text after its end', [dict(text, type='response.output_text.done', text='Looking up.'),
                                    dict(text, type='response.output_text.delta', delta='')], [message]),
        ]:
            with self.subTest(name):
                final['response']['output'] = output
                self.events = [*live, final]
                self.exchange(3)

    def test_valid_replies_are_not_refused(self):
        # Text can begin in the announcement, and other events are the peer's own.
        message, final = self.items[1], self.events[-1]
        opening = dict(message, content=[dict(message['content'][0], text='Looking')])
        extension = {'type': 'extension', 'item_id': 'not-an-output'}
        final['response']['output'] = [message]
        self.events = [{'type': 'response.output_item.added', 'output_index': 0, 'item': opening}, extension,
                       {'type': 'response.output_text.delta', 'item_id': 'msg', 'output_index': 0,
                        'content_index': 0, 'delta': ' up.'}, final]
        self.assertEqual(self.exchange()[2], extension)

    def test_interleaved_fragments(self):
        # Two calls arrive one byte at a time, in turn. Each must add up to its
        # own final arguments, however often the stream switches between them.
        a, b = self.items[2], dict(self.items[2], id='second', call_id='call-second')
        a['arguments'] = '"' + 'x' * 126 + '"'
        b['arguments'] = '"' + 'y' * 126 + '"'
        final = self.events[-1]
        final['response']['output'] = [a, b]
        deltas = [{'type': 'response.function_call_arguments.delta', 'output_index': slot,
                   'item_id': item['id'], 'delta': item['arguments'][i]}
                  for i in range(128) for slot, item in enumerate((a, b))]
        self.events = [*deltas, final]
        self.exchange()
        a['arguments'] += ' '
        self.exchange(3)
        self.events.insert(-1, dict(deltas[0], delta=' '))
        self.exchange()
        self.events = [*deltas[:2], dict(deltas[0], type='response.function_call_arguments.done',
                                         arguments='not-a-prefix'), final]
        self.exchange(3)

    def test_slots_and_record_boundary(self):
        self.events = [answer('limit', 'ok')]
        items = self.events[0]['response']['output']
        items[:] = [dict(items[0], id=str(i)) for i in range(64)]
        self.body['input'] = ''
        self.body['input'] = 'a' * (65536 - len(line(self.body)) + 1)
        self.assertEqual(len(line(self.body)), 65537)  # Includes the LF.
        self.exchange()
        items.append(dict(items[0], id='64'))
        self.exchange(3)
        self.body['input'] += 'a'
        self.exchange(1)

    def test_live_deltas_and_delayed_tail(self):
        # Force the escape introducer to be the last byte of a read page.
        # Do not send the terminal before seeing the delta at the reader.
        for suffix, code in [(b'', 2), (b'.\nextra\n', 2), (b'.\n', 0)]:
            with self.subTest(suffix=suffix):
                self.live(suffix, code)

    def live(self, suffix, code):
        arguments = json.dumps({'q': 'A"],}\\\n🌦'}, ensure_ascii=False)
        delta, terminal = lookup('check', arguments)[-2:]
        delta['a_pad'] = ''
        delta['a_pad'] = 'p' * (4095 - line(delta).index(b'\\'))
        data = line(delta)
        self.assertEqual(data[4095:4096], b'\\')
        proc = subprocess.Popen(CMD, stdin=subprocess.PIPE, stdout=subprocess.PIPE, bufsize=0)

        def receive():
            ready, _, _ = select.select([proc.stdout], [], [], 8)
            self.assertTrue(ready, 'no live output before the terminal')
            return json.loads(proc.stdout.readline())

        try:
            proc.stdin.write(line(self.cards) + line(self.body))
            self.assertEqual(receive()['prompt_cache_key'], 'check')
            proc.stdin.write(data[:4096])
            proc.stdin.write(data[4096:])
            self.assertEqual(receive(), delta)
            proc.stdin.write(line(terminal))
            self.assertFalse(select.select([proc.stdout], [], [], 0.05)[0])
            rest, _ = proc.communicate(suffix, timeout=8)
            self.assertEqual(proc.returncode, code)
            if code == 0:
                self.assertEqual(json.loads(rest)['response']['output'][2]['arguments'], arguments)
            else:
                self.assertEqual(rest, b'')
        finally:
            if proc.poll() is None:
                proc.kill()
            proc.wait()
            proc.stdin.close()
            proc.stdout.close()


if __name__ == '__main__':
    if len(sys.argv) < 2:
        raise SystemExit('usage: python3 checks.py /path/to/worker')
    CMD = command(sys.argv.pop(1))
    unittest.main(verbosity=2)
