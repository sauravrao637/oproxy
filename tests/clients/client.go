package main

import (
	"io"
	"net/http"
	"os"
)

func main() {
	reply, err := http.Post(os.Args[1], "text/plain", os.Stdin)
	if err != nil {
		panic(err)
	}
	if _, err := io.Copy(os.Stdout, reply.Body); err != nil {
		panic(err)
	}
}
