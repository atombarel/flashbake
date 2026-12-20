package main

import (
	"fmt"
	"os"
	"runtime"
	"strings"
	"syscall"
)

func must(e error) {
	if e != nil {
		panic(e)
	}
}
func read(p string) string { b, e := os.ReadFile(p); must(e); return strings.TrimSpace(string(b)) }
func main() {
	runtime.LockOSThread()
	const cg = "/sys/fs/cgroup"
	path := strings.TrimPrefix(read("/proc/self/cgroup"), "0::")
	if !strings.HasPrefix(path, "/kubepods.slice/") || read(cg+path+"/memory.max") != "8589934592" || read(cg+path+"/cpu.max") != quota() {
		panic("expected limited job")
	}
	must(syscall.Unshare(syscall.CLONE_NEWNS | syscall.CLONE_NEWCGROUP))
	must(syscall.Mount("", "/", "", syscall.MS_REC|syscall.MS_PRIVATE, ""))
	must(syscall.Mount(cg+path, cg, "", syscall.MS_BIND, ""))
	if read("/proc/self/cgroup") != "0::/" || read(cg+"/memory.max") != "8589934592" || read(cg+"/cpu.max") != quota() {
		panic("cgroup mismatch")
	}
	fmt.Println("job cgroup verified")
	must(syscall.Exec("/bin/sh", []string{"sh", "-ec", os.Args[1]}, os.Environ()))
}

func quota() string {
	if os.Getenv("BENCH_CPU_LIMIT") == "4" {
		return "400000 100000"
	}
	return "max 100000"
}
