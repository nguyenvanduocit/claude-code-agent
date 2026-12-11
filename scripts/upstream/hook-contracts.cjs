// Compare the hook wire declarations embedded in the CLI with its companion SDK.
const fs = require('node:fs');
const [compiler, cliFile, sdkFile, output] = process.argv.slice(2);
const ts = require(compiler);

function contracts(file) {
  const program = ts.createProgram([file], { noResolve: true, strictNullChecks: true });
  const source = program.getSourceFile(file);
  if (program.getSyntacticDiagnostics(source).length) throw Error('Invalid declarations in ' + file);
  const checker = program.getTypeChecker();
  const roots = [];
  function visit(node) {
    if (ts.isTypeAliasDeclaration(node) && node.name.text === 'HookInput') roots.push(node);
    ts.forEachChild(node, visit);
  }
  visit(source);
  if (roots.length !== 1 || !ts.isUnionTypeNode(roots[0].type)) throw Error('Unexpected HookInput in ' + file);
  const events = {};
  const printer = ts.createPrinter({removeComments: true});
  for (const member of roots[0].type.types) {
    const type = checker.getTypeFromTypeNode(member);
    const event = type.getProperty('hook_event_name');
    if (!event) throw Error('Missing discriminator in ' + member.getText());
    const name = checker.getTypeOfSymbolAtLocation(event, member);
    if (!name.isStringLiteral() || Object.hasOwn(events, name.value)) throw Error('Ambiguous hook discriminator');
    const fields = {};
    for (const field of checker.getPropertiesOfType(type)) {
      const decl = field.valueDeclaration ?? field.declarations?.[0];
      if (!decl?.type) throw Error('Unsupported field ' + field.name);
      // Print the declared type (including nested shapes) without documentation or indentation.
      const expression = printer.printNode(ts.EmitHint.Unspecified, decl.type, source).trim();
      fields[field.name] = {optional: Boolean(field.flags & ts.SymbolFlags.Optional), type: expression};
    }
    events[name.value] = fields;
  }
  return events;
}

const cli = contracts(cliFile);
const sdk = contracts(sdkFile);
const differences = [];
for (const event of new Set([...Object.keys(cli), ...Object.keys(sdk)])) {
  if (!cli[event] || !sdk[event]) {
    differences.push({ event, presentIn: cli[event] ? 'cli' : 'sdk' });
    continue;
  }
  for (const field of new Set([...Object.keys(cli[event]), ...Object.keys(sdk[event])])) {
    const left = cli[event][field] ?? null;
    const right = sdk[event][field] ?? null;
    if (JSON.stringify(left) !== JSON.stringify(right)) differences.push({event, field, cli: left, sdk: right});
  }
}
fs.writeFileSync(output, JSON.stringify({cli, sdk, differences}, null, 2) + '\n');
const fields = Object.values(cli).reduce((sum, event) => sum + Object.keys(event).length, 0);
console.log(`Compared ${Object.keys(cli).length} embedded hook inputs (${fields} field occurrences including inherited fields) with ${Object.keys(sdk).length} Agent SDK hook inputs. Found ${differences.length} declaration differences. Named field types are compared by spelling.`);
