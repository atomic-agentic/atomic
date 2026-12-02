// SPDX-License-Identifier: Apache-2.0

import { connectHostObjects } from "atomic-renderer:///atomal/src/channel/host_client.ts";

// The fixture prepends the approved proposal to this entry module.
const channel = globalThis.__atomicChannel;
const host = connectHostObjects(channel);

async function propose(request) {
  try {
    return await host.propose(request);
  } catch (error) {
    return { code: error.code, message: error.message };
  }
}

const changedInput = {
  ...approved,
  key: [approved.key[0], { name: "changed-input" }],
  input: { ...approved.input, head: "0".repeat(40) },
};
const changedBinding = {
  ...approved,
  key: [approved.key[0], { name: "changed-binding" }],
  tool: { ...approved.tool, binding: { ...approved.tool.binding, repository: "test/other" } },
};
channel.send({
  report: [
    await propose(changedInput),
    await propose(changedBinding),
    await propose(approved),
    await propose(approved),
  ],
});
