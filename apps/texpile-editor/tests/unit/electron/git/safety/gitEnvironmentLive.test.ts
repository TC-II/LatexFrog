// simple-git keeps git's own variables (GIT_*, EDITOR, ...) from the git it starts unless each is
// named. The app's git runs on the author's environment and its own variables (GIT_OPTIONAL_LOCKS,
// the sign-in prompt's), so dropping them breaks signing in and lets a status take the index lock.
import { describe, it, expect, afterEach, vi } from 'vitest';
import { writeFileSync } from 'node:fs';
import { join } from 'node:path';
import { git } from '../../../../../../../electron/src/git/gitService';
import { netGit } from '../../../../../../../electron/src/git/remote/gitRemote';
import { AVAILABLE, run, tempDir, removeTempDirs } from '../gitLiveFixture';

afterEach(() => {
	vi.unstubAllEnvs();
	removeTempDirs();
});

describe.skipIf(!AVAILABLE)('the environment git runs with', () => {
	it("keeps the inherited environment's git variables", async () => {
		const root = tempDir('texpile-env-');
		run(root, 'init', '-q');
		const config = join(root, 'global-config');
		writeFileSync(config, '[user]\n\tname = From The Environment\n');
		vi.stubEnv('GIT_CONFIG_GLOBAL', config);
		vi.stubEnv('EDITOR', 'the-authors-editor');
		vi.stubEnv('GIT_EDITOR', undefined);
		for (const g of [git(root), netGit(root)]) {
			expect((await g.raw(['config', '--get', 'user.name'])).trim()).toBe('From The Environment');
			expect((await g.raw(['var', 'GIT_EDITOR'])).trim()).toBe('the-authors-editor');
		}
	});

	it("passes the sign-in bridge's variables to a git that talks to a remote", async () => {
		const root = tempDir('texpile-env-');
		run(root, 'init', '-q');
		const auth = { GIT_ASKPASS: 'ask-in-the-window', SSH_ASKPASS: 'ask-in-the-window', GIT_EDITOR: 'added-by-the-app' };
		expect((await netGit(root, auth).raw(['var', 'GIT_EDITOR'])).trim()).toBe('added-by-the-app');
	});
});
