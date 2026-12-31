/*
 * Copyright (c) 2023 anatawa12 and other contributors
 * SPDX-License-Identifier: MPL-2.0
 *
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at http://mozilla.org.
 */

import type React from "react";
import { useEffect, useEffectEvent, useRef, useState } from "react";
import { Button } from "@/components/ui/button";
import { DialogFooter, DialogTitle } from "@/components/ui/dialog";
import { Progress } from "@/components/ui/progress";
import type { TauriCreateBackupProgress } from "@/lib/bindings";
import { commands } from "@/lib/bindings";
import { callAsyncCommand } from "@/lib/call-async-command";
import type { DialogContext } from "@/lib/dialog";
import { tc } from "@/lib/i18n";
import { nameFromPath } from "@/lib/os";
import { toastNormal, toastSuccess, toastWarning } from "@/lib/toast";

const MAX_SKIPPED_NAMES = 5;

export function BackupProjectDialog({
	projectPath,
	dialog,
	header,
}: {
	projectPath: string;
	dialog: DialogContext<null | "cancelled">;
	header?: React.ReactNode;
}) {
	const [progress, setProgress] = useState<TauriCreateBackupProgress>({
		proceed: 0,
		total: 1,
		last_proceed: "",
		written_bytes: 0,
		total_bytes: 0,
		bytes_per_sec: 0,
	});

	const cancelRef = useRef<() => void>(undefined);

	const start = useEffectEvent(
		(projectPath: string, dialog: DialogContext<null | "cancelled">) => {
			const [cancel, promise] = callAsyncCommand(
				commands.projectCreateBackup,
				[projectPath],
				(progress) => {
					setProgress((prev) => {
						if (prev.proceed > progress.proceed) return prev;
						return progress;
					});
				},
			);

			cancelRef.current = cancel;

			promise
				.then((x) => {
					if (!header) {
						if (x === "cancelled") {
							toastNormal(tc("projects:toast:backup canceled"));
						} else {
							toastSuccess(
								tc("projects:toast:backup succeeded with name", {
									name: nameFromPath(x.backup_path),
								}),
							);
						}
					}
					// Shown even with header, since the backup is incomplete.
					if (x !== "cancelled" && x.skipped.length > 0) {
						toastWarning(
							tc("projects:toast:backup skipped entries", {
								count: x.skipped.length,
								names:
									x.skipped.slice(0, MAX_SKIPPED_NAMES).join(", ") +
									(x.skipped.length > MAX_SKIPPED_NAMES ? ", ..." : ""),
							}),
						);
					}
					return x === "cancelled" ? x : null;
				})
				.then(dialog.close, dialog.error);
		},
	);

	useEffect(() => {
		start(projectPath, dialog);
	}, [projectPath, dialog]);

	const isFinalizing =
		progress.proceed >= progress.total && (progress.total_bytes ?? 0) > 0;

	return (
		<div className={"contents whitespace-normal"}>
			<DialogTitle>{header ?? tc("projects:dialog:backup header")}</DialogTitle>
			<div>
				<p>
					{tc("projects:dialog:creating backup of...", {
						name: nameFromPath(projectPath),
					})}
				</p>
				<p>
					{tc("projects:dialog:proceed k/n", {
						count: progress.proceed,
						total: progress.total,
					})}
				</p>
				<p
					className={
						"overflow-hidden w-full whitespace-pre font-mono text-xs text-muted-foreground my-1"
					}
				>
					{progress.last_proceed || "Collecting files..."}
				</p>
				<Progress
					value={isFinalizing ? progress.written_bytes : progress.proceed}
					max={isFinalizing ? progress.total_bytes : progress.total}
				/>
			</div>
			<DialogFooter>
				<Button className="mr-1" onClick={() => cancelRef.current?.()}>
					{tc("general:button:cancel")}
				</Button>
			</DialogFooter>
		</div>
	);
}
