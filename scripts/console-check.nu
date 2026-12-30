#!/usr/bin/env nu
# The embedded nushell console: parse the script and build its widget tree
# headlessly. Pure nu, so it runs wherever nu runs, Windows included:
#
#   nu scripts/console-check.nu
#
# scripts/console-check.sh is the bash door to it (and skips where nu is
# not installed). A parse error in nu/console.nu shows up here as the
# spawned nu failing, with the parser's message on stderr.

cd ($env.FILE_PWD | path dirname)

let tree = (nu --no-config-file -c 'use nu/console.nu; console build | debug')

if not ($tree =~ 'quota') {
    error make --unspanned {msg: 'the console widget tree lost its quota pane'}
}
print 'console: ok'
