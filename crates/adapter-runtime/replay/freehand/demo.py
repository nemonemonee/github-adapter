"""Offline, deterministic FreeHand turn. No GitHub login or network required."""
import json
import platform
import subprocess
import sys
from pathlib import Path

MODEL = 'gpt-6.3-astra'


def line(value):
    return json.dumps(value, ensure_ascii=False, separators=(',', ':'),
                      sort_keys=True, allow_nan=False).encode() + b'\n'


def catalog():
    return {'data': [{
        'id': MODEL, 'name': 'Fixture', 'vendor': 'OpenAI', 'model_picker_enabled': True,
        'policy': {'state': 'enabled'}, 'supported_endpoints': ['/responses'],
        'capabilities': {
            'type': 'chat', 'limits': {'max_context_window_tokens': 32000, 'max_output_tokens': 1000},
            'supports': {'tool_calls': True, 'parallel_tool_calls': True,
                         'reasoning_effort': ['high', 'max']},
        },
    }]}


def prompt(key):
    return {
        'model': MODEL, 'input': [{'role': 'user', 'content': 'Look up tomorrow’s forecast.'}],
        'tools': [{'type': 'function', 'name': 'lookup', 'parameters': {'type': 'object'}}],
        'include': ['reasoning.encrypted_content', 'output.encrypted_content'],
        'max_output_tokens': 2000, 'prompt_cache_key': key, 'reasoning': {'effort': 'max'},
        'parallel_tool_calls': True, 'stream': True, 'store': False,
    }


def answer(key, text):
    return {'type': 'response.completed', 'response': {
        'id': 'resp-' + key, 'object': 'response', 'model': MODEL, 'status': 'completed',
        'output': [{'id': 'msg', 'type': 'message', 'role': 'assistant', 'status': 'completed',
                    'content': [{'type': 'output_text', 'text': text, 'annotations': []}]}],
        'usage': {'input_tokens': 1, 'output_tokens': 1, 'total_tokens': 2},
    }}


def lookup(key, arguments='{}'):
    final = answer(key, 'Looking up.')
    result = final['response']
    reason = {'id': 'rs', 'type': 'reasoning', 'summary': []}
    call = {'type': 'function_call', 'id': 'fc', 'name': 'lookup', 'arguments': arguments,
            'call_id': 'call-' + key}
    message = result['output'][0]
    result['output'] = [reason, message, call]
    # Incomplete, repeated item.done snapshots. The tool only appears in the terminal.
    return [
        {'type': 'response.created', 'response': {'id': result['id'], 'status': 'in_progress',
                                                 'store': True, 'output': []}},
        {'type': 'response.output_item.done', 'output_index': 0,
         'item': dict(reason, encrypted_content='opaque-' + key)},
        {'type': 'response.output_text.delta', 'item_id': 'msg', 'output_index': 1,
         'content_index': 0, 'delta': 'Looking up.'},
        {'type': 'response.output_item.done', 'output_index': 1, 'item': message},
        {'type': 'response.output_item.done', 'output_index': 1, 'item': message},
        {'type': 'response.function_call_arguments.delta', 'item_id': 'fc', 'output_index': 2,
         'delta': arguments},
        final,
    ]


def command(executable):
    runner = [] if platform.machine() == 'x86_64' else ['qemu-x86_64-static', '-cpu', 'max']
    return [*runner, str(Path(executable).resolve(strict=True))]


def unique(pairs):
    result = dict(pairs)
    if len(result) != len(pairs):
        raise ValueError('Duplicate object key from worker')
    return result


def run(cmd, cards, request, events, *, end=True):
    records = b''.join(map(line, (cards, request, *events)))
    p = subprocess.run(cmd, input=records + (b'.\n' if end else b''),
                       stdout=subprocess.PIPE, timeout=12)
    output = [json.loads(row, object_pairs_hook=unique) for row in p.stdout.splitlines()]
    return p.returncode, output


def show(cmd):
    body = prompt('demo')
    print('1. FreeHand → GitHub (synthetic)')
    code, output = run(cmd, catalog(), body, lookup('demo'))
    if code or len(output) != 5:
        raise SystemExit(f'First turn failed, worker status {code}.')
    request, *visible = output
    print('   Request:', json.dumps(request, ensure_ascii=False))
    for event in visible:
        print('  ', event['type'], event.get('delta', ''))
    items = visible[-1]['response']['output']
    call, = [v for v in items if v['type'] == 'function_call']
    if call['arguments'] != '{}' or visible[-1]['response']['store']:
        raise SystemExit('Unexpected arguments or stateful response.')
    print('2. Returning synthetic result for', call['call_id'])
    result = {'type': 'function_call_output', 'call_id': call['call_id'], 'output': 'Sunny'}
    body['input'].extend([*items, result])
    code, output = run(cmd, catalog(), body, [answer('next', result['output'])])
    if code or output[0]['input'] != body['input'] or items[0].get('encrypted_content') != 'opaque-demo':
        raise SystemExit('Could not replay the complete ordered transcript.')
    text = output[-1]['response']['output'][0]['content'][0]['text']
    if text != 'Sunny':
        raise SystemExit('Unexpected follow-up.')
    print('   Answer:', text)


if __name__ == '__main__':
    if len(sys.argv) != 2:
        raise SystemExit('usage: python3 demo.py /path/to/worker')
    show(command(sys.argv[1]))
