module github.com/impalasys/talon/sdk/examples/go

go 1.26.0

require (
	github.com/impalasys/talon/sdk/go/talon-client v0.0.0
	github.com/impalasys/talon/sdk/go/talon-server v0.0.0
)

require (
	github.com/golang-jwt/jwt/v5 v5.3.1 // indirect
	golang.org/x/net v0.60.0 // indirect
	golang.org/x/sys v0.48.0 // indirect
	golang.org/x/text v0.42.0 // indirect
	google.golang.org/genproto/googleapis/rpc v0.0.0-20260817212433-ac3dfec99bb1 // indirect
	google.golang.org/grpc v1.85.0 // indirect
	google.golang.org/protobuf v1.36.12 // indirect
)

replace github.com/impalasys/talon/sdk/go/talon-client => ../../go/talon-client

replace github.com/impalasys/talon/sdk/go/talon-server => ../../go/talon-server
