"use strict";
// The configuration of a node as the engine has it: in opentag.db (ADR-0024), which a test reads and changes with the command
// `opentag-engine config`, as a person does.
const fs = require("fs"), os = require("os"), path = require("path");
const { execFileSync } = require("child_process");

// `name` is project.json (parsed) or node.yaml (text); `dir` is the configuration folder
function stored(engine, dir, name) {
  const text = execFileSync(engine, ["config", "show", name, "--config", dir], { encoding: "utf8", maxBuffer: 1 << 28, stdio: ["ignore", "pipe", "pipe"] });
  return name.endsWith(".json") ? JSON.parse(text) : text;
}

function store(engine, dir, name, content) {
  const tmp = fs.mkdtempSync(path.join(os.tmpdir(), "opentag-stored-")), file = path.join(tmp, name);
  try {
    fs.writeFileSync(file, typeof content === "string" ? content : JSON.stringify(content));
    execFileSync(engine, ["config", "import", file, "--config", dir], { stdio: ["ignore", "pipe", "pipe"] });
  } finally {
    fs.rmSync(tmp, { recursive: true });
  }
}

module.exports = { stored, store };
