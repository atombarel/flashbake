FROM mcr.microsoft.com/dotnet/sdk:8.0 AS build
WORKDIR /src
COPY Total.csproj .
RUN dotnet restore --ignore-failed-sources -p:NuGetAudit=false
COPY Program.cs .
RUN dotnet publish --no-restore -c Release -o /out
FROM mcr.microsoft.com/dotnet/runtime:8.0
WORKDIR /app
COPY --from=build /out/ ./
USER app
ENTRYPOINT ["dotnet", "Total.dll"]
