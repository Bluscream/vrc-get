/*
 * Copyright (c) 2023 anatawa12 and other contributors
 * SPDX-License-Identifier: MPL-2.0
 *
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at http://mozilla.org.
 */

import { useQuery, useQueryClient } from "@tanstack/react-query";
import { unityStatusQueryOptions } from "@/components/OpenUnityButton";
import { DropdownMenuItem } from "@/components/ui/dropdown-menu";
import { closeUnity, killUnity } from "@/lib/close-unity";
import { tc } from "@/lib/i18n";

// The menu items to close and kill Unity, shown only while Unity is open for the project.
export function CloseUnityMenuItems({ projectPath }: { projectPath: string }) {
	const queryClient = useQueryClient();
	const statusOptions = unityStatusQueryOptions(projectPath);
	const { data: unityStatus } = useQuery(statusOptions);

	if (unityStatus == null || unityStatus.status === "Closed") return null;

	const run = async (action: (projectPath: string) => Promise<void>) => {
		await action(projectPath);
		await queryClient.invalidateQueries(statusOptions);
	};

	return (
		<>
			<DropdownMenuItem onClick={() => void run(closeUnity)}>
				{tc("projects:button:close unity")}
			</DropdownMenuItem>
			<DropdownMenuItem
				onClick={() => void run(killUnity)}
				className={"text-destructive focus:text-destructive"}
			>
				{tc("projects:menuitem:kill unity")}
			</DropdownMenuItem>
		</>
	);
}
