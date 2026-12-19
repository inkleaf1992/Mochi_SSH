// Local protocol fixture for the Rust integration suite; never uses real servers.
const fs = require('node:fs');
const path = require('node:path');
const os = require('node:os');
const readline = require('node:readline');
const { createFixture } = require('./fixture');
(async () => {
  const fixture = await createFixture({
    ed25519: process.argv.includes('--ed25519'),
    directTcpip: process.argv.includes('--direct-tcpip'),
    forwardOut: process.argv.includes('--forward-out')
  });
  const directory = fs.mkdtempSync(path.join(os.tmpdir(), 'mochi_ssh-fixture-'));
  const keyPath = path.join(directory, 'id_rsa');
  fs.writeFileSync(keyPath, fixture.keyAuth, { mode: 0o600 });
  console.log(JSON.stringify({ port: fixture.port, keyPath }));
  const input = readline.createInterface({ input: process.stdin });
  input.on('line', line => {
    if (line === 'stats') console.log(JSON.stringify({ windows: fixture.windows, commands: fixture.commands, authentications: fixture.authentications }));
  });
  input.on('close', async () => {
    await fixture.close();
    fs.rmSync(directory, { recursive: true, force: true });
  });
})().catch(error => { console.error(error); process.exit(1); });
