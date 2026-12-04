"""Parse the SNBT subset `data get` prints, keeping NBT types, float bits and structure distinct."""

import struct

__all__ = ['SnbtError', 'flatten', 'parse_snbt', 'path_text', 'record', 'walk']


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


def _number(kind, token):
    """A number keeps its tag kind; a float keeps the exact bits (0.0f and -0.0f differ)."""
    try:
        if kind in 'fd':
            value = float(token)
            packed = struct.pack('>f', value) if kind == 'f' else struct.pack('>d', value)
            return (kind, (value, int.from_bytes(packed, 'big')))
        return (kind, int(token))
    except (ValueError, OverflowError) as error:
        raise SnbtError(f'bad {kind} number: {token!r}') from error


def _parse_value(text, index):
    index = _skip(text, index)
    if index >= len(text):
        raise SnbtError('missing value')
    char = text[index]
    if char == '<':
        raise SnbtError('folded output')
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
    if any(ch.isspace() for ch in token):
        raise SnbtError(f'missing separator before {token!r}')
    if '<' in token or '>' in token:
        raise SnbtError(f'folded output: {token!r}')
    if len(token) > 1 and token[-1] in 'bslfdBSLFD':
        try:
            return _number(token[-1].lower(), token[:-1]), index
        except SnbtError:
            pass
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
        if text[index] == '<':
            raise SnbtError('folded output')
        if text[index] == '"' or text[index] == "'":
            key, index = _parse_string(text, index, text[index])
        else:
            start = index
            while index < len(text) and text[index] != ':':
                index += 1
            key = text[start:index].strip()
            if not key or any(ch.isspace() for ch in key):
                raise SnbtError(f'missing separator or quoted key before {key!r}')
        index = _skip(text, index)
        if index >= len(text) or text[index] != ':':
            raise SnbtError(f'missing ":" after {key!r}')
        value, index = _parse_value(text, index + 1)
        out[key] = value
        index = _skip(text, index)
        if index < len(text) and text[index] == ',':
            index += 1
            continue
        if index < len(text) and text[index] == '}':
            return out, index + 1
        raise SnbtError(f'missing "," after {key!r}')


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
            if value[0] != kind.lower():
                raise SnbtError(f'{value[0]!r} value in {kind} array')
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
        if index < len(text) and text[index] == '<':
            raise SnbtError('folded output')
        value, index = _parse_value(text, index)
        values.append(value)
        index = _skip(text, index)
        if index < len(text) and text[index] == ',':
            index += 1
            continue
        if index < len(text) and text[index] == ']':
            return values, index + 1
        raise SnbtError('missing "," in list')


def parse_snbt(text: str):
    value, index = _parse_value(text, 0)
    index = _skip(text, index)
    if index != len(text):
        raise SnbtError(f'trailing text at {index}: {text[index:index + 40]!r}')
    return value


def _escape(key):
    """A key's dots, brackets, slashes and backslashes are escaped, so a key never reads as structure."""
    for char in ('\\', '/', '.', '[', ']'):
        key = key.replace(char, '\\' + char)
    return key


def path_text(path):
    """The printable form of a structural path: keys joined by dots, list entries as `[i]`."""
    text = ''
    for kind, item in path:
        if kind == 'index':
            text += f'[{item}]'
        else:
            text += ('.' if text else '') + _escape(item)
    return text or '$'


def walk(value, path=()):
    """Leaf paths as tuples of ('key', text) and ('index', int): structure is never flattened away."""
    if isinstance(value, dict):
        if not value:
            yield path, ('empty', 'compound')
            return
        for key in sorted(value):
            yield from walk(value[key], path + (('key', str(key)),))
    elif isinstance(value, list):
        if not value:
            yield path, ('empty', 'list')
            return
        for index, item in enumerate(value):
            yield from walk(item, path + (('index', index),))
    else:
        yield path, value


def flatten(value):
    """Leaf paths and values; an empty compound/list stays a value so absence cannot compare equal."""
    for path, item in walk(value):
        yield path_text(path), item


def record(value):
    return {path_text(path): item for path, item in walk(value)}
