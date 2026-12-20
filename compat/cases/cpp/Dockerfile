FROM gcc:14 AS build
WORKDIR /src
COPY main.cpp .
RUN g++ -O2 -static -o /total main.cpp
FROM scratch
COPY --from=build /total /total
USER 1000
ENTRYPOINT ["/total"]
