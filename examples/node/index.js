const fs = require("node:fs");
const uid = Number(fs.readFileSync("uid", "utf8").trim());
if (uid === 0 || process.getuid() !== uid) throw new Error("unexpected builder uid");
console.log("Node", process.version, "uid", uid);
