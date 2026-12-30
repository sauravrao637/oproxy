import React from 'react';
/* JSON as text. `JSON.parse` rounds large numbers, turns `1.0` into `1` and drops
   repeated keys, so what people see or edit must not go through it. */

const JSON_TOKENS = /"(?:[^"\\]+|\\.)*"|[{}[\],:]|[^\s{}[\],:"]+/g;

/**
 * Indents JSON and keeps every value as it is written. `show` may replace a value,
 * given as text, that belongs to `key`. Throws if the text is not JSON.
 */
function formatJson(text, show = value => value) {
  JSON.parse(text);
  const tokens = text.match(JSON_TOKENS);
  let at = 0;
  const format = (indent, key) => {
    const open = tokens[at++];
    const close = { '{': '}', '[': ']' }[open];
    if (!close) return show(open, key);
    if (tokens[at] === close) return show(open + tokens[at++], key);
    const inner = `${indent}  `;
    const items = [];
    do {
      const name = open === '{' ? tokens[at++] : null;
      if (name) at += 1;
      items.push(name ? `${name}: ${format(inner, JSON.parse(name))}` : format(inner));
    } while (tokens[at++] === ',');
    return show(`${open}\n${inner}${items.join(`,\n${inner}`)}\n${indent}${close}`, key);
  };
  return format('');
}

/** Colours formatted JSON. */
function highlightJson(text) {
  const kinds = { t: 'bool', f: 'bool', n: 'null', '"': 'str' };
  return text.split(/("(?:[^"\\]+|\\.)*"(?:: )?|[\w.+-]+)/).map((part, i) => {
    if (i % 2 === 0) return <span key={i} className="punct">{part}</span>;
    if (part.endsWith('": ')) return <React.Fragment key={i}><span className="key">{part.slice(0, -2)}</span><span className="punct">: </span></React.Fragment>;
    return <span key={i} className={kinds[part[0]] || 'num'}>{part}</span>;
  });
}

Object.assign(window, { formatJson, highlightJson });
