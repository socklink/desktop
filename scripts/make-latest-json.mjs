// Write the updater manifest for the signed installers in <dir>.
// Usage: node scripts/make-latest-json.mjs <dir> <owner/repo>
import fs from 'node:fs';
import path from 'node:path';

const [dir, repo] = process.argv.slice(2);
const { version } = JSON.parse(fs.readFileSync('src-tauri/tauri.conf.json', 'utf8'));

function platform(suffix) {
  const name = `SockLink_${version}_${suffix}`;
  for (const file of [name, `${name}.sig`]) {
    if (!fs.existsSync(path.join(dir, file))) throw new Error(`Missing ${file} in ${dir}`);
  }
  return {
    signature: fs.readFileSync(path.join(dir, `${name}.sig`), 'utf8').trim(),
    url: `https://github.com/${repo}/releases/download/v${version}/${name}`,
  };
}

const manifest = {
  version,
  notes: `Release v${version}`,
  pub_date: new Date().toISOString(),
  platforms: {
    'linux-x86_64': platform('amd64.deb'),
    'windows-x86_64': platform('x64-setup.exe'),
  },
};
fs.writeFileSync(path.join(dir, 'latest.json'), `${JSON.stringify(manifest, null, 2)}\n`);
