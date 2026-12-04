// Builds assets\ublock.txt and assets\resources.json from a download folder laid out as
//   lists\*.min.txt, brave\resources.json, ubo\src\js\... (from a uBlock Origin release).
// `resources` mode runs uBlock's JavaScript, so give Node read access only:
//   node --permission --allow-fs-read=<downloads> --allow-fs-read=<this file> \
//     tools/build-filters.mjs resources <downloads> > assets/resources.json
//   node tools/build-filters.mjs lists <downloads> > assets/ublock.txt
import { readFileSync } from 'node:fs';
import { join, resolve } from 'node:path';
import { pathToFileURL } from 'node:url';

const [mode, folder] = process.argv.slice(2);
const dir = resolve(folder);

// The preprocessor variables that are true for a desktop Chromium engine. All others are false.
const ENV = new Set(['env_chromium', 'env_edge']);

// The engine ignores `!#if` blocks, so resolve them here.
function preprocess(text) {
  const truth = (expression) =>
    expression.split('||').some((any) =>
      any.split('&&').every((term) => {
        const name = term.replace(/[\s()!]/g, '');
        return ENV.has(name) !== term.trim().startsWith('!');
      }));
  const stack = [];
  return text.split('\n').filter((line) => {
    if (line.startsWith('!#if ')) stack.push(truth(line.slice(5)));
    else if (line.startsWith('!#else')) stack.push(!stack.pop());
    else if (line.startsWith('!#endif')) stack.pop();
    else return stack.every(Boolean);
    return false;
  }).join('\n');
}

if (mode === 'lists') {
  for (const name of ['filters', 'privacy', 'unbreak', 'quick-fixes']) {
    const text = readFileSync(join(dir, 'lists', `${name}.min.txt`), 'utf8');
    process.stdout.write(preprocess(text.replace(/\r/g, '')) + '\n');
  }
} else if (mode === 'resources') {
  const source = join(dir, 'ubo', 'src', 'js', 'resources', 'scriptlets.js');
  const { builtinScriptlets } = await import(pathToFileURL(source));
  const taken = new Set();
  const resources = [];
  const add = (resource) => {
    if (taken.has(resource.name)) return;
    resource.aliases = (resource.aliases ?? []).filter((alias) => !taken.has(alias));
    [resource.name, ...resource.aliases].forEach((name) => taken.add(name));
    resources.push(resource);
  };
  for (const s of builtinScriptlets) {
    add({
      name: s.name,
      aliases: s.aliases ?? [],
      kind: { mime: s.name.endsWith('.fn') ? 'fn/javascript' : 'application/javascript' },
      content: Buffer.from(s.fn.toString()).toString('base64'),
      dependencies: s.dependencies ?? [],
      permission: s.requiresTrust ? 1 : 0,
    });
  }
  JSON.parse(readFileSync(join(dir, 'brave', 'resources.json'), 'utf8')).forEach(add);
  process.stdout.write(JSON.stringify(resources));
} else {
  throw new Error('usage: build-filters.mjs lists|resources <downloads>');
}
