const fs = require('node:fs')
fs.mkdirSync('dist')
fs.writeFileSync('dist/index.js', 'console.log(' + JSON.stringify(require('demo')) + ', process.getuid())')
