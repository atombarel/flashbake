package main

import (
	"archive/tar"
	"bytes"
	"compress/gzip"
	"crypto/sha256"
	"encoding/json"
	"fmt"
	"io"
	"net/http"
	"os"
	"path"
	"sort"
	"strings"
)

type desc struct {
	Digest, MediaType string
	Size              int64
}
type manifest struct {
	Config            desc
	Layers, Manifests []desc
}
type config struct {
	RootFS struct {
		Diff []string `json:"diff_ids"`
	}
	Config struct {
		User, WorkingDir     string
		Entrypoint, Cmd, Env []string
		Labels               map[string]string
	}
}

func check(e error) {
	if e != nil {
		panic(e)
	}
}
func hash(r io.Reader) string {
	h := sha256.New()
	_, e := io.Copy(h, r)
	check(e)
	return fmt.Sprintf("sha256:%x", h.Sum(nil))
}

var root string

func get(s string) io.ReadCloser {
	req, _ := http.NewRequest("GET", root+s, nil)
	req.Header.Set("Accept", "application/vnd.oci.image.index.v1+json, application/vnd.oci.image.manifest.v1+json, application/vnd.docker.distribution.manifest.v2+json, application/vnd.docker.distribution.manifest.list.v2+json")
	r, e := http.DefaultClient.Do(req)
	check(e)
	if r.StatusCode != 200 {
		panic(r.Status)
	}
	return r.Body
}
func read(s string, d desc, v any) {
	r := get(s)
	defer r.Close()
	b, e := io.ReadAll(r)
	check(e)
	if d.Digest != "" && (int64(len(b)) != d.Size || hash(bytes.NewReader(b)) != d.Digest) {
		panic("digest")
	}
	check(json.Unmarshal(b, v))
}
func main() {
	name, tag, _ := strings.Cut(os.Args[2], ":")
	root = "http://" + os.Args[1] + "/v2/" + name + "/"
	var m manifest
	read("manifests/"+tag, desc{}, &m)
	if len(m.Manifests) > 0 {
		d := m.Manifests[0]
		m = manifest{}
		read("manifests/"+d.Digest, d, &m)
	}
	var c config
	read("blobs/"+m.Config.Digest, m.Config, &c)
	files := map[string]string{}
	extra := len(os.Args) > 3 && os.Args[3] == "packages"
	size := int64(0)
	for i, d := range m.Layers {
		size += d.Size
		r := get("blobs/" + d.Digest)
		h := sha256.New()
		lr := &io.LimitedReader{R: io.TeeReader(r, h), N: d.Size + 1}
		var raw io.Reader = lr
		if strings.Contains(d.MediaType, "gzip") {
			z, e := gzip.NewReader(lr)
			check(e)
			raw = z
		}
		diff := sha256.New()
		body := io.TeeReader(raw, diff)
		t := tar.NewReader(body)
		for {
			f, e := t.Next()
			if e == io.EOF {
				break
			}
			check(e)
			p := path.Clean("/" + f.Name)
			if strings.HasPrefix(path.Base(p), ".wh.") {
				delete(files, path.Join(path.Dir(p), strings.TrimPrefix(path.Base(p), ".wh.")))
				continue
			}
			pkg := p == "/usr/bin/jq" || p == "/usr/bin/curl" || p == "/usr/bin/python3" || strings.HasSuffix(p, "/site-packages/requests/__init__.py") || strings.HasSuffix(p, "/site-packages/click/__init__.py")
			if (extra && pkg) || strings.HasPrefix(p, "/app/") || p == "/index.html" || p == "/service" || p == "/revision" || p == "/usr/bin/git" {
				files[p] = fmt.Sprintf("%d:%d:%o:%d:%s:%s", f.Uid, f.Gid, f.Mode, f.Typeflag, f.Linkname, hash(t))
			}
		}
		_, e := io.Copy(io.Discard, body)
		check(e)
		r.Close()
		if lr.N != 1 || fmt.Sprintf("sha256:%x", h.Sum(nil)) != d.Digest || fmt.Sprintf("sha256:%x", diff.Sum(nil)) != c.RootFS.Diff[i] {
			panic(d.Digest)
		}
	}
	if len(files) == 0 {
		panic("missing workload")
	}
	if len(os.Args) > 3 && os.Args[3] == "compare" {
		if x, ok := files["/app/Dockerfile"]; ok {
			files["/app/Dockerfile"] = strings.Split(x, "sha256:")[0]
		}
	}
	if extra {
		if strings.HasPrefix(path.Base(name), "d-") {
			if files["/usr/local/lib/python3.12/site-packages/requests/__init__.py"] == "" || (files["/usr/local/lib/python3.12/site-packages/click/__init__.py"] != "") != (tag == "deps") {
				panic("Python packages")
			}
		} else if files["/usr/bin/git"] == "" || files["/usr/bin/curl"] == "" || files["/usr/bin/python3"] == "" || (files["/usr/bin/jq"] != "") != (tag == "deps") {
			panic("Debian packages")
		}
	}
	list := []string{}
	for k, v := range files {
		list = append(list, k+"="+v)
	}
	sort.Strings(list)
	fmt.Println(size, len(files), hash(strings.NewReader(strings.Join(list, "\n"))))
	check(json.NewEncoder(os.Stdout).Encode(c.Config))
}
