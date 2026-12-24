import * as fs from 'node:fs';
import * as path from 'node:path';
import * as vscode from 'vscode';
import {
	LanguageClient,
	LanguageClientOptions,
	ServerOptions,
	TransportKind,
} from 'vscode-languageclient/node';

let client: LanguageClient | undefined;

const SERVER_BINARY = process.platform === 'win32' ? 'zsh-lsp.exe' : 'zsh-lsp';

/**
 * Locate the `zsh-lsp` binary.
 *
 * The `zsh-ide.serverPath` setting wins; otherwise we look for a binary bundled
 * with the extension, then for one built in a development checkout (where the
 * extension lives at `<repo>/vscode` and cargo writes to
 * `<repo>/zsh-ls/target/<profile>`).
 */
function resolveServerPath(context: vscode.ExtensionContext): string | undefined {
	const configured = vscode.workspace.getConfiguration('zsh-ide').get<string>('serverPath');
	if (configured) {
		return configured;
	}

	const candidates = [
		context.asAbsolutePath(path.join('bin', SERVER_BINARY)),
		context.asAbsolutePath(path.join('..', 'zsh-ls', 'target', 'debug', SERVER_BINARY)),
		context.asAbsolutePath(path.join('..', 'zsh-ls', 'target', 'release', SERVER_BINARY)),
	];
	return candidates.find(candidate => fs.existsSync(candidate));
}

export async function activate(context: vscode.ExtensionContext): Promise<void> {
	const command = resolveServerPath(context);
	if (!command) {
		void vscode.window.showWarningMessage(
			`Zsh IDE: no server binary found. Build it with 'cargo build' in zsh-ls/ and set "zsh-ide.serverPath" if it's somewhere else.`,
		);
		return;
	}

	// vscode-languageclient pipes the server's stderr here,
	// so anything zsh-ls writes with eprintln! is readable from the
	// Output panel (or via the zsh-ide.showServerOutput command).
	const outputChannel = vscode.window.createOutputChannel('Zsh IDE', { log: true });
	context.subscriptions.push(
		outputChannel,
		vscode.commands.registerCommand('zsh-ide.showServerOutput', () => outputChannel.show()),
	);
	outputChannel.info(`starting ${command}`);

	const serverOptions: ServerOptions = {
		command,
		args: [],
		transport: TransportKind.stdio,
	};

	// We don't ship a grammar (or a language id) of our own: VS Code's built-in
	// `shellscript` language already claims .zsh files, so the client listens
	// for that language id and narrows it down to the files that are plausibly
	// zsh. Loose files outside a workspace folder can't be matched by a
	// pattern, so they don't get the server.
	const zshPatterns = [
		'**/*.zsh',
		'**/*.zsh-theme',
		'**/.zshrc',
		'**/.zshenv',
		'**/.zprofile',
		'**/.zlogin',
		'**/.zlogout',
		'**/zshrc',
		'**/zshenv',
		'**/zprofile',
		'**/zlogin',
		'**/zlogout',
	];

	const clientOptions: LanguageClientOptions = {
		documentSelector: zshPatterns.map(pattern => ({ language: 'shellscript', pattern })),
		outputChannel,
	};

	client = new LanguageClient('zsh-ide', 'Zsh IDE', serverOptions, clientOptions);
	context.subscriptions.push(client);
	await client.start();
}

export async function deactivate(): Promise<void> {
	await client?.stop();
	client = undefined;
}
