package config

import (
	"github.com/caarlos0/env/v11"
)

type (
	Settings struct {
		HTTP      HTTP      `envPrefix:"HTTP_"`
		Postgres  Postgres  `envPrefix:"POSTGRES_"`
		Telemetry Telemetry `envPrefix:"TELEMETRY_"`
	}
	HTTP struct {
		Port int `env:"PORT" envDefault:"8080"`
	}
	Postgres struct {
		Host     string `env:"HOST"`
		Port     int    `env:"PORT" envDefault:"5432"`
		Database string `env:"DATABASE" envDefault:"notifier"`
		User     string `env:"USER" envDefault:"user"`
		Pass     string `env:"PASS"`
	}
	Telemetry struct {
		Enabled bool `env:"ENABLED" envDefault:"false"`
	}
)

func Load() *Settings {
	s := &Settings{}
	if err := env.Parse(s); err != nil {
		panic(err)
	}
	return s
}
