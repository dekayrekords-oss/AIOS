"""Construct a separate verified copy of the portable assistant host test.

The original input tree and its catalog stay immutable. No model data.
"""
import hashlib
import json
import sys
from pathlib import Path

assert __debug__ and len(sys.argv) == 2
source = Path.cwd()
dest = Path(sys.argv[1])
assert source.resolve() == source and dest.resolve()==dest and not dest.exists()
dest.mkdir(mode=0o700)
def read(path):
    p = source / path
    assert p.resolve() == p and p.is_file() and source in p.parents
    return p.read_bytes()

def put(path, data):
    p = dest / path
    assert p.resolve() == p and dest in p.parents
    p.parent.mkdir(mode=0o700, parents=True, exist_ok=True)
    with p.open('xb') as f:
        f.write(data)

def digest(data):
    return hashlib.sha256(data).hexdigest()

name = 'records/vision_reply.py'
bindings = json.loads(read('stability/pinned.json'))
data = read(name)
assert digest(data) == bindings[name] == '627e49c52ad048a70ab34765a3b30814b1b200d1fa5d78fec0c1c60750168886'
changes = [
    ("def direction_question(q):", "# Match bounded, affirmative questions about this simulation. This is a\n# read-only dispatch decision. Neither a verb nor generated text can move it.\ndef _plain_query(text):\n    text = re.sub(r\"\\b(what|where|which|how|who)'s\\b\", r\"\\1 is\", text.lower())\n    text = re.sub(r\"\\b(robot|cart|slide|arm|camera)'s\\b\", r\"\\1\", text)\n    text = ' '.join(re.findall(r'[a-z0-9]+', text))\n    for _ in range(4):\n        text = re.sub(r'^(?:please|(?:can|could|would) you|tell me|let me know) ', '', text)\n    return re.sub(r' (?:right now|currently|now|please)$', '', text)\n\n_SUBJECT = r'(?:(?:our |my |the |this )?(?:simulated )?(?:robot|cart|slide|arm)|it|we)'\n_SIGNAL = r'(?:speed|velocity|direction|position|status|location)'\n_COMMAND = r'(?:(?:what|where) is |(?:get|read|show|give|check|report)(?: me)? )?'\n_ARTICLE = r'(?:the |this |my |our |your )?(?:current |live )?'\n\ndef direction_question(q):\n    if _previous_direction(q):\n        return True\n    t = _plain_query(q)\n    return any(re.fullmatch(rule, t) for rule in (\n        _COMMAND + _ARTICLE + _SUBJECT + r' (?:current |live )?' + _SIGNAL,\n        _COMMAND + _ARTICLE + _SIGNAL + r' of ' + _SUBJECT,\n        r'(?:which way|what way|what direction|which direction|how fast) (?:is|are) '\n        + _SUBJECT + r' (?:currently )?(?:moving|going|traveling|travelling)',\n        r'(?:where|how fast) (?:is|are) ' + _SUBJECT,\n        r'(?:which way|what way|what direction|which direction|how fast) '\n        + _SUBJECT + r' (?:is|are) (?:currently )?(?:moving|going|traveling|travelling)',\n        r'where ' + _SUBJECT + r' (?:is|are)',\n        r'(?:if|whether) ' + _SUBJECT + r' (?:is|are) (?:moving|stopped|stationary|still)',\n        r'(?:is|are) ' + _SUBJECT + r' (?:currently )?(?:moving|going|stopped|stationary|still|running)'\n        + r'(?: (?:left|right|left or right|right or left))?',\n        _SUBJECT + r' (?:is )?(?:moving|stopped|stationary)',\n    ))\n\ndef _camera_query(question, eyes):\n    t = _plain_query(question)\n    # A definition or an abstract explanation is not a request for a frame.\n    if re.match(r'^(?:what is (?:a|an) |what does (?:a|an) |how (?:does|can) (?:a|an) '\n                r'|what is (?:vision|machine vision|computer vision)$|what does (?:the word|the term) )', t):\n        return False\n    if eyes['interested'](question) or eyes['interested'](t):\n        return True\n    subject = r'(?:(?:the |this |your |our |my )?(?:robot|camera|cart|slide|arm)|you|it)'\n    surface = r'(?:the |this |your |our |my )?(?:conveyor(?: belt)?|belt|path|lane|track|frame|image|view|camera(?: feed)?|way)'\n    where = r'(?:in front of ' + subject + r'|ahead|(?:on|in|across|blocking) ' + surface + r')'\n    item = r'(?:something|anything|an? (?:item|object|obstacle)|(?:any )?(?:items|objects|obstacles))'\n    return any(re.fullmatch(rule, t) for rule in (\n        r'(?:what|which)(?: (?:items|objects|obstacles))? (?:is|are)(?: visible)? ' + where,\n        r'(?:is|are) (?:there )?' + item + r'(?: visible)? ' + where,\n        r'(?:is|are) ' + surface + r' (?:clear|blocked|empty|occupied)',\n        r'what ' + subject + r' (?:is|are) (?:seeing|looking at|detecting|observing|tracking)',\n        r'what ' + subject + r' (?:can )?(?:see|sees|detect|detects|recognize|recognizes)',\n        r'what (?:is|are) ' + subject + r' (?:seeing|looking at|detecting|observing|tracking)',\n        r'(?:what|which)(?: (?:items|objects|obstacles))? (?:can|do|does) ' + subject\n        + r' (?:see|detect|identify|recognize)(?: ' + where + r')?',\n        r'(?:(?:do|can|does) ' + subject + r' )?(?:see|detect|identify|recognize) ' + item\n        + r'(?: ' + where + r')?',\n        r'(?:show|check|describe|read|identify|inspect)(?: me)? ' + _ARTICLE\n        + r'(?:camera |live )?(?:camera|image|objects|view|scene|frame|picture|feed|obstacles)',\n        r'what is (?:blocking|in front of) ' + subject,\n    ))\n\ndef _observation_route(question, eyes):\n    # The joint protocol has one sensor slot and one general language\n    # slot. It cannot substantiate a second measurement or a nested joint.\n    rest = parallel_question(question)\n    if rest is not None:\n        if (parallel_question(rest) is not None or _camera_query(rest, eyes)\n                or direction_question(rest)):\n            raise Failed('Please ask for the two sensor readings separately.')\n        return False, True, rest\n    if direction_question(question):\n        return False, True, None\n    return _camera_query(question, eyes), False, None\n\ndef _previous_direction(q):"),
    ("            visual=self.eyes['interested'](q)\n            seen=None\n            second=None if visual else parallel_question(q)\n            if second and not self.sim:raise Failed('No simulation reader. Try again.')", "            visual, measured, second = _observation_route(q, self.eyes)\n            seen=None\n            if (visual or measured) and not self.sim:\n                raise Failed('No simulation reader. No live sample is available.')"),
    ("                elif second or direction_question(q):", "                elif measured:"),
]
text = data.decode()
for old, new in changes:
    assert text.count(old)==1
    text = text.replace(old,new)
new_data = text.encode()
assert digest(new_data) == '49ce35f5d1a8f7b58a2ceb12cb9621fc36f0fb036723848499693301c516f7ec'
for old, new in reversed(changes):
    assert text.count(new)==1
    text = text.replace(new,old)
assert text.encode() == data
for path in ('routes.py', 'stability/recovery_b.py','reset.py','verify_bridge.py','records/eye.py','additional.py'):
    put(path, read(path))
put(name,new_data)
bindings[name] = digest(new_data)
put('stability/pinned.json', (json.dumps(bindings, sort_keys=True, indent=2)+'\n').encode())
print("ROUTE_DRIVER",bindings[name],"patches",len(changes),"reversible",True)
