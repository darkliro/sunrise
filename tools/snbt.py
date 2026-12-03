"""Parse the SNBT subset `data get` prints, keeping NBT types distinct.

No prepared game data or `tools.lab` import: callers and tests can use this
module on a clean checkout. Values are Python structures whose leaves are
`('b'|'s'|'i'|'l'|'f'|'d', number)`, `('I'|'L'|'B', tuple)`, or `('str', text)`.
"""

__all__ = ['SnbtError', 'flatten', 'parse_snbt', 'record']


class SnbtError(ValueError):
    pass


def _skip(text, index):
    while index < len(text) and text[index] in ' \t\r\n':
        index += 1
    return index


def _parse_string(text, index, quote='"'):
    index += 1
    out = []
    while index < len(text):
        char = text[index]
        if char == '\\':
            index += 1
            escape = text[index]
            if escape == 'u':
                digits = text[index + 1:index + 5]
                if len(digits) != 4:
                    raise SnbtError('short \\u escape')
                try:
                    out.append(chr(int(digits, 16)))
                except ValueError as error:
                    raise SnbtError(f'bad \\u escape: {digits!r}') from error
                index += 5
            else:
                out.append({'n': '\n', 't': '\t', 'r': '\r', 'b': '\b', 'f': '\f',
                            '"': '"', "'": "'", '\\': '\\'}.get(escape, escape))
                index += 1
        elif char == quote:
            return ''.join(out), index + 1
        else:
            out.append(char)
            index += 1
    raise SnbtError('unterminated string')


def _parse_value(text, index):
    index = _skip(text, index)
    if index >= len(text):
        raise SnbtError('missing value')
    char = text[index]
    if char == '{':
        return _parse_compound(text, index)
    if char == '[':
        return _parse_bracket(text, index)
    if char in '"\'':
        value, index = _parse_string(text, index, char)
        return ('str', value), index
    start = index
    while index < len(text) and text[index] not in ',]}':
        index += 1
    token = text[start:index].strip()
    if not token:
        raise SnbtError('empty value')
    if len(token) > 1 and token[-1] in 'bslfdBSL':
        suffix, number = token[-1], token[:-1]
        kind = suffix.lower()
        try:
            return (kind, int(number) if kind in 'bsl' else float(number)), index
        except ValueError:
            return ('str', token), index
    try:
        return ('i', int(token)), index
    except ValueError:
        return ('str', token), index


def _parse_compound(text, index):
    index += 1
    out = {}
    while True:
        index = _skip(text, index)
        if index >= len(text):
            raise SnbtError('unterminated compound')
        if text[index] == '}':
            return out, index + 1
        if text[index] == '"' or text[index] == "'":
            key, index = _parse_string(text, index, text[index])
        else:
            start = index
            while index < len(text) and text[index] != ':':
                index += 1
            key = text[start:index].strip()
        index = _skip(text, index)
        if index >= len(text) or text[index] != ':':
            raise SnbtError(f'missing ":" after {key!r}')
        value, index = _parse_value(text, index + 1)
        out[key] = value
        index = _skip(text, index)
        if index < len(text) and text[index] == ',':
            index += 1


def _parse_bracket(text, index):
    index += 1
    index = _skip(text, index)
    if index + 1 < len(text) and text[index] in 'BIL' and text[index + 1] == ';':
        kind = text[index]
        index = _skip(text, index + 2)
        if index < len(text) and text[index] == ']':
            return (kind, ()), index + 1
        values = []
        while True:
            value, index = _parse_value(text, index)
            if value[0] not in 'bsli':
                raise SnbtError(f'non-integer in {kind} array: {value!r}')
            values.append(value[1])
            index = _skip(text, index)
            if index < len(text) and text[index] == ',':
                index += 1
                continue
            if index < len(text) and text[index] == ']':
                return (kind, tuple(values)), index + 1
            raise SnbtError('unterminated array')
    values = []
    while True:
        index = _skip(text, index)
        if index < len(text) and text[index] == ']':
            return values, index + 1
        value, index = _parse_value(text, index)
        values.append(value)
        index = _skip(text, index)
        if index < len(text) and text[index] == ',':
            index += 1


def parse_snbt(text: str):
    value, index = _parse_value(text, 0)
    index = _skip(text, index)
    if index != len(text):
        raise SnbtError(f'trailing text at {index}: {text[index:index + 40]!r}')
    return value


def flatten(value, path=''):
    """Leaf paths; an empty compound/list stays a value so absence cannot compare equal."""
    if isinstance(value, dict):
        if not value:
            yield path or '$', ('empty', 'compound')
            return
        for key in sorted(value):
            yield from flatten(value[key], f'{path}.{key}' if path else key)
    elif isinstance(value, list):
        if not value:
            yield path or '$', ('empty', 'list')
            return
        for index, item in enumerate(value):
            yield from flatten(item, f'{path}[{index}]')
    else:
        yield path or '$', value


def record(value):
    return {path: item for path, item in flatten(value)}
