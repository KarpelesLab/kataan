// `node:punycode`: RFC 3492's samples, the IDNA label mapping, UCS-2
// helpers and the errors. (Its DEP0040 warning goes to stderr.)
'use strict';
const punycode = require('punycode');
console.log(Object.keys(punycode).join(), punycode.version, require('node:punycode') === punycode);
const samples = [
  'ليهمابتكلموشعربي؟',
  '他们为什么不说中文',
  'Pročprostěnemluvíčesky',
  'למההםפשוטלאמדבריםעברית',
  'यहलोगहिन्दीक्योंनहींबोलसकतेहैं',
  'なぜみんな日本語を話してくれないのか',
  '세계의모든사람들이한국어를이해한다면얼마나좋을까',
  'почемужеонинеговорятпорусски',
  'PorquénopuedensimplementehablarenEspañol',
  'TạisaohọkhôngthểchỉnóitiếngViệt',
  '3年B組金八先生',
  '安室奈美恵-with-SUPER-MONKEYS',
  'Hello-Another-Way-それぞれの場所',
  'ひとつ屋根の下2',
  'MajiでKoiする5秒前',
  'パフィーdeルンバ',
  'そのスピードで',
  '-> $1.00 <-',
  'mañana', 'ü', 'abc', '', '😀 emoji', 'a-b-c-ü'
];
for (const s of samples) {
  const e = punycode.encode(s);
  console.log(JSON.stringify(e), punycode.decode(e) === s);
}
for (const d of ['mañana.com', 'bücher.example', 'user@ñandú.com', 'xn--maana-pta.com', '例え.テスト',
  'a。b．c｡d', 'already.ascii', 'MAÑANA.com', 'Ab.CD']) {
  console.log(d, '->', punycode.toASCII(d), '->', punycode.toUnicode(punycode.toASCII(d)));
}
console.log(punycode.toUnicode('XN--MAANA-PTA.com'), punycode.decode('ABC-'), punycode.decode('-> $1.00 <--'));
console.log(punycode.ucs2.decode('a😀b\ud800'), punycode.ucs2.encode([97, 0x1f600, 0xd800]).length);
for (const bad of ['ü-', 'a-9999999999', '99999999999', 'abc-!', 'ab-z9']) {
  try { console.log(JSON.stringify(bad), JSON.stringify(punycode.decode(bad))); } catch (e) { console.log(JSON.stringify(bad), e.name, e.message); }
}
