// `tty.WriteStream#getColorDepth`'s terminal-type rules (not run on
// Windows, which answers from its version before reading the terminal type).
'use strict';
const P = require('tty').WriteStream.prototype;
const envs = [
  {}, { TMUX: '1' }, { CI: '1' }, { CI: '1', GITHUB_ACTIONS: '1' }, { CI: '1', TRAVIS: '1' }, { CI: '1', CI_NAME: 'codeship' },
  { TEAMCITY_VERSION: '9.1.0' }, { TEAMCITY_VERSION: '8.0.0' }, { TERM_PROGRAM: 'iTerm.app', TERM_PROGRAM_VERSION: '3.0' },
  { TERM_PROGRAM: 'iTerm.app', TERM_PROGRAM_VERSION: '2.9' }, { TERM_PROGRAM: 'Apple_Terminal' }, { TERM_PROGRAM: 'HyperTerm' },
  { COLORTERM: 'truecolor' }, { COLORTERM: '24bit' }, { COLORTERM: '1' }, { TERM: 'xterm-256color' }, { TERM: 'xterm' },
  { TERM: 'screen' }, { TERM: 'linux' }, { TERM: 'xterm-kitty' }, { TERM: 'mosh' }, { TERM: 'terminator' }, { TERM: 'unknown' },
  { TERM: 'rxvt-unicode-24bit' }, { TERM: 'cons25' }, { TERM: 'vt100' }, { TERM: 'ANSI' },
];
for (const e of envs) console.log(JSON.stringify(e), P.getColorDepth.call(null, e));
