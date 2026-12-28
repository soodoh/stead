// `exec` returns a failed command's exit code, so a Step that needs it to work checks it.
import { exec } from "stead";

export async function output(
	cmd: string,
	args: readonly string[],
	options: Parameters<typeof exec>[2] = {},
): Promise<string> {
	const result = await exec(cmd, args, options);
	if (result.code !== 0) {
		throw new Error(
			`${cmd} ended with ${result.signal ?? result.code}: ${result.stderr}`,
		);
	}
	return result.stdout.trim();
}
