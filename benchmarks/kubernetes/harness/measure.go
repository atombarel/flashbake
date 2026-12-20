package main

import (
	"fmt"
	"os"
	"os/exec"
	"path/filepath"
	"strconv"
	"strings"
	"syscall"
	"time"
)

func read(p string) string {
	b, e := os.ReadFile(p)
	if e != nil {
		panic(e)
	}
	return strings.TrimSpace(string(b))
}
func num(s string) int64 {
	v, e := strconv.ParseInt(s, 10, 64)
	if e != nil {
		panic(e)
	}
	return v
}
func stats(cg string) (int64, int64, int64) {
	var w int64
	for _, l := range strings.Split(read(cg+"/io.stat"), "\n") {
		if strings.HasPrefix(l, os.Getenv("DEVICE")+" ") {
			for _, s := range strings.Fields(l) {
				if strings.HasPrefix(s, "wbytes=") {
					w = num(s[7:])
				}
			}
		}
	}
	return num(read("/sys/class/net/eth0/statistics/rx_bytes")), num(read("/sys/class/net/eth0/statistics/tx_bytes")), w
}
func cpu(cg string) map[string]int64 {
	m := map[string]int64{}
	for _, l := range strings.Split(read(cg+"/cpu.stat"), "\n") {
		f := strings.Fields(l)
		m[f[0]] = num(f[1])
	}
	return m
}
func main() {
	if os.Args[1] == "evict" {
		err := filepath.Walk(".", func(p string, f os.FileInfo, e error) error {
			if e != nil {
				return e
			}
			if f.Mode().IsRegular() {
				x, e := os.Open(p)
				if e != nil {
					return e
				}
				defer x.Close()
				_, _, errno := syscall.Syscall6(syscall.SYS_FADVISE64, x.Fd(), 0, 0, 4, 0, 0)
				if errno != 0 {
					return errno
				}
			}
			return nil
		})
		if err != nil {
			panic(err)
		}
		return
	}
	cg := "/sys/fs/cgroup" + strings.TrimPrefix(read("/proc/self/cgroup"), "0::")
	if os.Getenv("SCOPED") == "1" {
		cg = "/sys/fs/cgroup"
	}
	if read(cg+"/memory.max") != "8589934592" || read(cg+"/cpu.max") != quota() {
		panic("limits")
	}
	cmd := exec.Command("sh", "-ec", os.Args[1])
	cmd.Stdout = os.Stdout
	cmd.Stderr = os.Stderr
	rx, tx, w := stats(cg)
	before := cpu(cg)
	start := time.Now()
	err := cmd.Run()
	t := time.Since(start)
	if err != nil {
		panic(err)
	}
	after := cpu(cg)
	for k, v := range before {
		after[k] -= v
	}
	a, b, c := stats(cg)
	fmt.Printf("MEASURE %.6f %d %d %d %s %d %d %d %d\n", t.Seconds(), a-rx, b-tx, c-w, read(cg+"/memory.peak"), after["usage_usec"], after["nr_throttled"], after["throttled_usec"], after["nr_periods"])
}

func quota() string {
	if os.Getenv("BENCH_CPU_LIMIT") == "4" {
		return "400000 100000"
	}
	return "max 100000"
}
