#!/usr/bin/env node
const { spawnSync } = require('node:child_process')
const { existsSync } = require('node:fs')
const { join } = require('node:path')

const target = `${process.platform}-${process.arch}`
const binary = join(__dirname, 'binaries', target, process.platform === 'win32' ? 'testchurn.exe' : 'testchurn')
if (!existsSync(binary)) {
  console.error(`testchurn: there is no binary for ${target} in this package.`)
  process.exit(2)
}
const { status, error } = spawnSync(binary, process.argv.slice(2), { stdio: 'inherit' })
if (error) console.error(`testchurn: ${error.message}`)
process.exit(status ?? 2)
