package main

import (
	"context"
	"crypto/tls"
	"fmt"
	"io"
	"log"
	"net"
	"net/http"
	"os/signal"
	"sync"
	"syscall"
	"time"

	"github.com/hashicorp/yamux"
	"golang.org/x/net/websocket"
)

type Tunnel struct {
	conn    *websocket.Conn
	session *yamux.Session
}

func NewTunnel(conn *websocket.Conn) (*Tunnel, error) {
	conn.PayloadType = websocket.BinaryFrame

	session, err := yamux.Server(conn, yamux.DefaultConfig())
	if err != nil {
		log.Println("create session:", err)
		return nil, err
	}

	return &Tunnel{
		conn:    conn,
		session: session,
	}, nil
}

func (t *Tunnel) Close() {
	if session := t.session; session != nil {
		_ = session.Close()
		t.session = nil
	}

	if conn := t.conn; conn != nil {
		_ = conn.Close()
		t.conn = nil
	}
}

// OpenStream 发起 stream, target: 目标地址, 例如: tcp://127.0.0.1:9001
func (t *Tunnel) OpenStream(target string) (*yamux.Stream, error) {
	// 发起 stream
	stream, err := t.session.OpenStream()
	if err != nil {
		log.Println("open stream:", err)
		return nil, err
	}
	log.Println("open stream")

	// 发送 CONNECT 请求
	connect := fmt.Sprintf("CONNECT %v\r\n", target)
	if _, err = stream.Write([]byte(connect)); err != nil {
		log.Println("write:", err)
		_ = stream.Close()
		return nil, err
	}

	return stream, nil
}

var tunnels []*Tunnel

func main() {
	log.SetFlags(log.LstdFlags | log.Lmicroseconds | log.Lshortfile)
	var once sync.Once

	http.HandleFunc("/yamux", func(w http.ResponseWriter, r *http.Request) {
		s := websocket.Server{
			Handshake: func(config *websocket.Config, request *http.Request) error {
				return nil
			},
			Handler: func(conn *websocket.Conn) {
				log.Println("New connection")
				tunnel, err := NewTunnel(conn)
				if err != nil {
					log.Println("create tunnel:", err)
					return
				}
				log.Println("create tunnel success")

				tunnels = append(tunnels, tunnel)

				once.Do(func() {
					go func() {
						httpDemo()
					}()
				})

				<-conn.Request().Context().Done()
			},
		}
		s.ServeHTTP(w, r)
	})

	go func() {
		_ = http.ListenAndServe(":9000", nil)
	}()

	ctx, _ := signal.NotifyContext(context.Background(), syscall.SIGINT, syscall.SIGTERM, syscall.SIGHUP)
	<-ctx.Done()
}

func httpDemo() {
	cli := &http.Client{
		Transport: &http.Transport{
			TLSClientConfig: &tls.Config{
				InsecureSkipVerify: true,
			},
			DialContext: func(ctx context.Context, network, addr string) (net.Conn, error) {
				if len(tunnels) == 0 {
					log.Println("not found tunnel")
					return nil, fmt.Errorf("not found tunnel")
				}
				tunnel := tunnels[0]
				if tunnel == nil {
					log.Println("not found tunnel")
					return nil, fmt.Errorf("not found tunnel")
				}

				stream, err := tunnel.OpenStream("tcp://180.76.199.86:443")
				if err != nil {
					log.Println("open stream:", err)
					return nil, err
				}

				return stream, nil
			},
		},
	}

	req, err := http.NewRequest(http.MethodGet, "https://raw.giteeusercontent.com/openeuler/kernel/raw/OLK-6.6/README?signature=DZnsl82RR4fdRb43pwyT5sRLku2ZsuC4u3RB7Nf4YPpwq05TOYNVmdL1dTyZd1vMQM4jy23o_MihVv5MJtyEuCDO9xTXwdGs1-YgXmLEUt7SGYMscmQgMYS3MHyz4GY77UxHBo19w_Qk1As6cD6DVX-bAMsqCKJC5jdciTSgEl4n2NqLTjNhHeC7U74_kkUvxtlOeOSD9jMSx46Rnb5uWh6bNSKme7ukYjNm_-yaT2MgGpXTX-AEPpAQqns4y_mtKnxCNsfUmTm33JHwkL1V7jpVoz2CTmE0PeLUTKLiT_xwKhqgEhVr", nil)
	if err != nil {
		log.Println("create request:", err)
		return
	}

	for {
		time.Sleep(time.Second * 5)

		reply, err := cli.Do(req)
		if err != nil {
			log.Println("do request:", err)
			continue
		}
		body, err := io.ReadAll(reply.Body)
		if err != nil {
			log.Println("read response body:", err)
			continue
		}

		_ = reply.Body.Close()

		log.Println(string(body))
	}
}
