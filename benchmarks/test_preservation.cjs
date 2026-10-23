/* Conservative JavaScript test extension check; TypeScript parser is supplied
 * by the research environment, never downloaded. JSON stdin/stdout only.
 * Canonical original-suite replay remains mandatory and independent. */
'use strict';
const fs = require('node:fs');
const ts = require(process.env.MICROGENTIC_TYPESCRIPT_PATH || 'typescript');
const input = JSON.parse(fs.readFileSync(0, 'utf8'));
function parse(source) {
  const file = ts.createSourceFile('test.cjs', source, ts.ScriptTarget.Latest, true, ts.ScriptKind.JS);
  if (file.parseDiagnostics.length) throw new Error('Invalid JavaScript');
  return file;
}
function shape(n) {
  if (!n) return null;
  const children = [];ts.forEachChild(n, c => {children.push(shape(c));});
  const text = ts.isIdentifier(n) || ts.isLiteralExpression(n) ? n.text : undefined;
  return {kind:n.kind, text, operator:n.operatorToken?.kind, declarationFlags:ts.isVariableDeclarationList(n)?n.flags&ts.NodeFlags.BlockScoped:undefined, children};
}
const same = (a,b) => JSON.stringify(shape(a)) === JSON.stringify(shape(b));
const literal = n => ts.isLiteralExpression(n) || [ts.SyntaxKind.TrueKeyword,ts.SyntaxKind.FalseKeyword,ts.SyntaxKind.NullKeyword].includes(n.kind)
  || (ts.isArrayLiteralExpression(n) && n.elements.every(literal));
function cases(a,b) {
  return ts.isArrayLiteralExpression(a) && ts.isArrayLiteralExpression(b)
    && b.elements.length >= a.elements.length
    && a.elements.every((v,i) => same(v,b.elements[i])) && b.elements.slice(a.elements.length).every(literal);
}
function predicate(a,b) {
  if(same(a,b)) return true;
  return ts.isBinaryExpression(b) && b.operatorToken.kind===ts.SyntaxKind.AmpersandAmpersandToken && predicate(a,b.left);
}
function assertion(n) {
  return ts.isExpressionStatement(n) && ts.isCallExpression(n.expression)
    && ts.isPropertyAccessExpression(n.expression.expression)
    && ts.isIdentifier(n.expression.expression.expression) && n.expression.expression.expression.text==='assert';
}
function test(n) {
  if(!ts.isExpressionStatement(n) || !ts.isCallExpression(n.expression)) return null;
  const c=n.expression;
  if(!ts.isIdentifier(c.expression) || c.expression.text!=='test' || c.arguments.length!==2 || !ts.isStringLiteral(c.arguments[0]))return null;
  const f=c.arguments[1];
  if(!(ts.isArrowFunction(f)||ts.isFunctionExpression(f)))return null;
  return {name:c.arguments[0].text,call:c,fn:f};
}
function sequence(a,b,module=false) {
  let i=0;
  const names=new Set(a.map(test).filter(Boolean).map(t=>t.name));
  for(const n of b) {
    if(i<a.length && extendsNode(a[i],n)) {i++;continue;}
    const extra=module?test(n):null;
    const tailVariable = !module && i===a.length && ts.isVariableStatement(n)
      && n.declarationList.declarations.every(d=>ts.isIdentifier(d.name)
        && !JSON.stringify(a.map(shape)).includes('"text":"'+d.name.text+'"'));
    if(module ? !(assertion(n) || (extra && !names.has(extra.name))) : !(assertion(n)||tailVariable))return false;
    if(extra)names.add(extra.name);
  }
  return i===a.length;
}
function extendsNode(a,b) {
  if(same(a,b))return true;
  if(a.kind!==b.kind)return false;
  const ta=test(a),tb=test(b);
  if(ta && tb) {
    // Registration, names, options, argument/async semantics cannot change.
    if(ta.name!==tb.name || JSON.stringify(ta.fn.parameters.map(shape))!==JSON.stringify(tb.fn.parameters.map(shape)))return false;
    const meta=f=>[f.kind,f.modifiers?.map(x=>x.kind)||[],f.asteriskToken?.kind,f.name?.text,f.type?.getText(),f.parameters.map(p=>p.getText())];
    if(JSON.stringify(meta(ta.fn))!==JSON.stringify(meta(tb.fn)))return false;
    const synchronousAssertion = n => {
      const statement=ts.factory.createExpressionStatement(n);
      return assertion(statement) && ['ok','equal','strictEqual','deepEqual','deepStrictEqual','throws','doesNotThrow','notEqual','notStrictEqual','match','doesNotMatch'].includes(n.expression.name.text);
    };
    if(ts.isBlock(ta.fn.body)&&ts.isBlock(tb.fn.body))return sequence(ta.fn.body.statements,tb.fn.body.statements);
    if(!ts.isBlock(ta.fn.body)&&ts.isBlock(tb.fn.body)&&synchronousAssertion(ta.fn.body))
      return sequence([ts.factory.createExpressionStatement(ta.fn.body)],tb.fn.body.statements);
    return extendsNode(ta.fn.body,tb.fn.body);
  }
  if(ts.isForOfStatement(a)&&ts.isForOfStatement(b)) {
    return !!a.awaitModifier===!!b.awaitModifier && same(a.initializer,b.initializer)
      && cases(a.expression,b.expression) && extendsNode(a.statement,b.statement);
  }
  if(ts.isBlock(a)&&ts.isBlock(b))return sequence(a.statements,b.statements);
  if(assertion(a)&&assertion(b)) {
    const x=a.expression,y=b.expression;
    if(x.arguments.length!==y.arguments.length)return false;
    const method=x.expression.name.text,other=y.expression.name.text;
    if(method==='equal' && other==='strictEqual')return x.arguments.every((n,i)=>same(n,y.arguments[i]));
    if(method==='ok' && other==='ok')return predicate(x.arguments[0],y.arguments[0]) && x.arguments.slice(1).every((n,i)=>same(n,y.arguments[i+1]));
  }
  if(ts.isCallExpression(a)&&ts.isCallExpression(b)) {
    // Concise arrow-function body assert.ok(a) -> assert.ok(a && extra).
    return extendsNode(ts.factory.createExpressionStatement(a),ts.factory.createExpressionStatement(b));
  }
  return false;
}
try {
  const a=parse(input.original),b=parse(input.collected);
  console.log(JSON.stringify({preserved:sequence(a.statements,b.statements,true),canonical_replay_required:true}));
} catch(error) {console.log(JSON.stringify({preserved:false,error:error.message}));}
