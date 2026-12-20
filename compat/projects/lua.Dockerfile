FROM gcc:14-bookworm AS build
WORKDIR /src
COPY . .
RUN make -j4 CFLAGS="-O2 -DLUA_USE_LINUX" MYLIBS=-ldl lua
FROM debian:bookworm-slim
COPY --from=build /src/lua /usr/local/bin/
USER 1001:1001
ENTRYPOINT ["lua","-e","local t={17,5,20};table.sort(t);print(table.concat(t,','))"]
