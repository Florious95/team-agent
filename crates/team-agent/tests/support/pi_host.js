// Runs a scripted Pi under the process identity of the real one: a `node` image titled `pi`
// in the pane's foreground group. The script shares the terminal and stays the only reader.
process.title = 'pi';
const [command, ...args] = process.argv.slice(2);
const { status } = require('node:child_process').spawnSync(command, args, { stdio: 'inherit' });
process.exit(status ?? 1);
