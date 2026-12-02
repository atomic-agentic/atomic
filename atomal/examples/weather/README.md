# Check the weather

[weather.mdx](weather.mdx) gives the model a `check_weather` tool with one
required string argument, `city`. Atomic validates the model's arguments and
passes the resulting object to `checkWeather({ city })`. The function looks
up a fixed observation for Oslo or Rome and reports when a city has no sample.

On Linux, use an Atomic build with v0.4 MDX support. Set `ATOMIC_MODEL_BASE_URL`
and `ATOMIC_MODEL` to an OpenAI-compatible endpoint and model that supports
tool calls. If the endpoint needs a bearer token, set `ATOMIC_MODEL_API_KEY`.
Run from this directory or copy just `weather.mdx` into an empty directory.

```sh
atomic run weather.mdx
```

For the Oslo prompt, the model calls `check_weather` with `{"city":"Oslo"}`.
Change Oslo to Rome in the last line of the MDX file to try the other sample.
The second turn uses the observation to answer, for example, “The sample weather in Oslo is 8 °C with rain.”
