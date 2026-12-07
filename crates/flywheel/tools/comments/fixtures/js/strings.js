#!/usr/bin/env node
const a = "// not a comment";
const b = '/* not */';
const c = `template // not ${"/* nor */"} and ${`nested // ${1}`} done`;
const d = /\/\/ not/g;
const e = /[/*]+/.test("x");
const f = a / 2 / 3;
const g = "http://example.com";
// real line comment
const h = 1; // trailing
/* real
   block */
const i = x /* inline */ + 1;
function k() {
  return /re\/*x/.test(s);
}
let d = e++ / 2; // real after postfix
if (x) /re\/\//.test(y); // real after paren
