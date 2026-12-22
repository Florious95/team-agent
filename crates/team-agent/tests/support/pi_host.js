// Runs a scripted Pi under the process identity of the real one: a `node` image titled `pi`
// in the pane's foreground group. The script shares the terminal and stays the only reader.
// A leading `pi --session-id <id>` only names the session, as the launch command of a real seat does.
process.title = 'pi';
const args = process.argv.slice(process.argv[2] === 'pi' ? 5 : 2);
const { status } = require('node:child_process').spawnSync(args[0], args.slice(1), { stdio: 'inherit' });
process.exit(status ?? 1);
